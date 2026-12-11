//! A robot's fixture: the folder holding what the suite checks one robot
//! against.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::path::{Component, Path, PathBuf};

use anyhow::{anyhow, bail, ensure, Context, Result};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::Value as Json;
use sha2::{Digest, Sha256};

/// The version of the fixture format this harness reads. Every file of a
/// fixtures root states the version it is written in as `format`.
pub const FORMAT: u32 = 1;

/// A robot's folder, loaded and checked.
#[derive(Debug, Clone)]
pub struct Fixture {
    /// The folder's name: the robot's id in case ids and in `pending.json`.
    pub id: String,
    /// `robot.json`.
    pub robot: Robot,
    /// `model.min.gltf`: the robot's glTF JSON.
    pub model: Json,
    /// What recorded the cases: a tool and the commit it ran, or `hand` for
    /// cases written by hand.
    pub recorded_by: String,
    /// `cases.json`'s cases, in file order.
    pub cases: Vec<Case>,
}

/// `robot.json`: what the robot is, where its fixture comes from, and how
/// its cases are judged.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Robot {
    pub format: u32,
    /// The robot's name, as people call it.
    pub name: String,
    /// The family of robots it belongs to (`reachy-mini`, `unitree-g1`),
    /// which a device bundle is keyed by.
    pub family: String,
    /// Where the fixture was taken from; `None` for a fixture written by
    /// hand.
    #[serde(default)]
    pub source: Option<Source>,
    /// What the robot has besides its inputs and HAL inputs, which every
    /// robot has.
    #[serde(default)]
    pub layers: Vec<Layer>,
    /// How far a number may stray from its record, by value kind; each kind
    /// left out takes [`Tolerances::default`]'s.
    #[serde(default)]
    pub tolerances: Tolerances,
    /// The device bundle its family runs, held in the fixture's `bundle/`
    /// folder; `None` for a robot whose model is all it has.
    #[serde(default)]
    pub bundle: Option<Bundle>,
}

/// A family's device bundle: the guest modules its devices run, with their
/// rig, behaviors and data files. The fixture keeps the bundle's files in its
/// `bundle/` folder, and `robot.json` pins each guest to the artifact its
/// source published, so a record always names the code that produced it.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Bundle {
    /// Each guest module the bundle runs; at least one.
    pub guests: Vec<Guest>,
}

/// A guest module of a bundle, pinned.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Guest {
    /// The guest's artifact, as a `/`-separated path under `bundle/`.
    pub path: String,
    /// What built it: `<owner>/<repository>@<commit>`.
    pub source: String,
    /// The version its source published it as.
    pub version: String,
    /// The artifact's SHA-256, in lowercase hex.
    pub sha256: String,
}

/// The file a fixture was taken from.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Source {
    /// The asset's id.
    pub asset: String,
    /// The published release the file belongs to; `None` for a file no
    /// release holds.
    #[serde(default)]
    pub release: Option<String>,
    /// The file's content hash.
    pub content_hash: String,
    /// The day the fixture was synced, as `YYYY-MM-DD`.
    pub synced: String,
}

/// What a robot has besides its inputs and its HAL inputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Layer {
    /// A control rig between its inputs and its HAL inputs.
    Rig,
    /// Transformations between its HAL inputs and what its motors receive.
    PostHal,
    /// Physical attributes: link masses and inertias, joint drives.
    Physics,
}

/// What a case checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Level {
    /// What loading the robot gives. A static case has no inputs.
    Static,
    /// The robot's inputs to its HAL inputs.
    Rig,
    /// Limit verdicts on short trajectories, and how a refused pose
    /// resolves.
    Limits,
    /// The robot's HAL inputs to what the device sends its motors.
    PostHal,
}

impl Level {
    const ALL: [Level; 4] = [Level::Static, Level::Rig, Level::Limits, Level::PostHal];

    /// The level's name in case ids and in the files.
    fn name(self) -> &'static str {
        match self {
            Level::Static => "static",
            Level::Rig => "rig",
            Level::Limits => "limits",
            Level::PostHal => "post-hal",
        }
    }

    /// The level named `name`.
    pub(crate) fn parse(name: &str) -> Option<Level> {
        Level::ALL.into_iter().find(|level| level.name() == name)
    }
}

impl fmt::Display for Level {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// What a case checks, which an implementation matches on to run it.
///
/// A static case's kind is its name, and a static case named otherwise fails
/// the load: a misspelt name is caught there, never read as a case an
/// implementation does not run. A case of another level is of its level's
/// kind, and its name is free.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    /// `static/chains`: the chains of the model's rig, and each serial
    /// chain's joints with their limits and defaults.
    Chains,
    /// `static/model`: the robot as a simulation reads it, its links and
    /// joints with their limits and physics.
    Model,
    /// `static/keys`: the device key of each joint's animatable, and the key
    /// meta its input and feedback carry.
    Keys,
    /// A Rig case: the robot's inputs to its HAL inputs.
    Rig,
    /// A Limits case: limit verdicts on a short trajectory, or how a pose
    /// the limits refuse resolves.
    Limits,
    /// A Post-HAL case: the robot's HAL inputs to what the device sends its
    /// motors.
    PostHal,
}

impl Kind {
    /// The kind of the case of `level` named `name`.
    fn of(level: Level, name: &str) -> Result<Kind, String> {
        Ok(match (level, name) {
            (Level::Static, "chains") => Kind::Chains,
            (Level::Static, "model") => Kind::Model,
            (Level::Static, "keys") => Kind::Keys,
            (Level::Static, _) => {
                return Err(format!(
                    "case `static/{name}`: a static case is `chains`, `model` or `keys`"
                ))
            }
            (Level::Rig, _) => Kind::Rig,
            (Level::Limits, _) => Kind::Limits,
            (Level::PostHal, _) => Kind::PostHal,
        })
    }

    /// The level of a case of this kind.
    pub fn level(self) -> Level {
        match self {
            Kind::Chains | Kind::Model | Kind::Keys => Level::Static,
            Kind::Rig => Level::Rig,
            Kind::Limits => Level::Limits,
            Kind::PostHal => Level::PostHal,
        }
    }
}

/// How an output is compared with its record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ValueKind {
    /// Equal to the record: ids, names, counts, verdicts.
    Exact,
    /// Numbers a closed-form map gives, such as forward kinematics, a mimic
    /// joint or a limit read from the model: within
    /// [`Tolerances::closed_form`].
    ClosedForm,
    /// Numbers a numeric solve gives, such as inverse kinematics or a
    /// platform's forward kinematics: within [`Tolerances::solve`].
    Solve,
}

/// The largest difference at which a number still matches its record, by
/// value kind. A record is compared number by number, so an array or an
/// object matches when each number in it does.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(rename_all = "kebab-case", default, deny_unknown_fields)]
pub struct Tolerances {
    pub closed_form: f64,
    pub solve: f64,
}

impl Default for Tolerances {
    /// 1e-9 for closed-form values, 1e-6 for solved ones, in the values'
    /// own units (metres, radians).
    fn default() -> Self {
        Tolerances {
            closed_form: 1e-9,
            solve: 1e-6,
        }
    }
}

impl Tolerances {
    /// The tolerance of `kind`: zero for exact values.
    pub(crate) fn of(&self, kind: ValueKind) -> f64 {
        match kind {
            ValueKind::Exact => 0.0,
            ValueKind::ClosedForm => self.closed_form,
            ValueKind::Solve => self.solve,
        }
    }
}

/// A case's recorded outputs: by value kind, then by output key.
pub type Outputs = BTreeMap<ValueKind, BTreeMap<String, Json>>;

/// One recorded case: what it feeds the robot, step by step, and what the
/// robot gave.
///
/// A case is a sequence of steps. In `cases.json`, a case of one step
/// writes its `inputs` and `outputs` beside its name, and a longer one lists
/// its `steps`; both load as steps.
#[derive(Debug, Clone, Deserialize)]
#[serde(try_from = "RawCase")]
pub struct Case {
    /// What it checks; its level is its kind's.
    pub kind: Kind,
    /// Unique within its level; it never holds a `/`. A static case's is its
    /// kind's name.
    pub name: String,
    /// How long one tick lasts, in seconds; `None` for a case whose outputs
    /// do not depend on time.
    pub period: Option<f64>,
    /// Its steps, in the order they run; at least one.
    pub steps: Vec<Step>,
}

impl Case {
    /// The case's level.
    pub fn level(&self) -> Level {
        self.kind.level()
    }
}

/// One step of a case: inputs written, ticks run, and what the robot gave
/// after them.
#[derive(Debug, Clone, PartialEq)]
pub struct Step {
    /// What the step writes before its first tick, in the shape its case's
    /// level and name define; `null` for none. A key written keeps its value
    /// until a later step writes it.
    pub inputs: Json,
    /// How many ticks the step runs; at least one.
    pub ticks: u32,
    /// The name its outputs are reported under; `None` for the step of a
    /// case of one step, and for a step that records nothing.
    pub name: Option<String>,
    /// What the robot gave after the step's last tick; empty for a step
    /// that records nothing.
    pub outputs: Outputs,
}

/// A case as `cases.json` writes it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCase {
    level: Level,
    name: String,
    #[serde(default)]
    period: Option<f64>,
    #[serde(default)]
    inputs: Json,
    #[serde(default)]
    outputs: Option<Outputs>,
    #[serde(default)]
    steps: Option<Vec<RawStep>>,
}

/// A step as `cases.json` writes it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawStep {
    #[serde(default)]
    inputs: Json,
    #[serde(default = "one")]
    ticks: u32,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    outputs: Outputs,
}

fn one() -> u32 {
    1
}

impl TryFrom<RawCase> for Case {
    type Error = String;

    fn try_from(raw: RawCase) -> Result<Case, String> {
        let kind = Kind::of(raw.level, &raw.name)?;
        let steps = match (raw.outputs, raw.steps) {
            (Some(outputs), None) => vec![Step {
                inputs: raw.inputs,
                ticks: 1,
                name: None,
                outputs,
            }],
            (None, Some(steps)) if raw.inputs.is_null() => steps
                .into_iter()
                .map(|step| Step {
                    inputs: step.inputs,
                    ticks: step.ticks,
                    name: step.name,
                    outputs: step.outputs,
                })
                .collect(),
            (None, Some(_)) => {
                return Err(format!(
                    "case `{}`: a case with steps writes its inputs in them",
                    raw.name
                ))
            }
            (Some(_), Some(_)) => {
                return Err(format!(
                    "case `{}`: a case has its outputs or its steps, not both",
                    raw.name
                ))
            }
            (None, None) => {
                return Err(format!(
                    "case `{}`: a case has outputs, or steps that record some",
                    raw.name
                ))
            }
        };
        Ok(Case {
            kind,
            name: raw.name,
            period: raw.period,
            steps,
        })
    }
}

/// `cases.json`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CasesFile {
    format: u32,
    recorded_by: String,
    cases: Vec<Case>,
}

impl Fixture {
    /// The fixture in `dir`: its `robot.json`, `model.min.gltf` and
    /// `cases.json`, each checked.
    pub fn load(dir: &Path) -> Result<Fixture> {
        let id = dir
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| anyhow!("{} has no UTF-8 name", dir.display()))?
            .to_string();
        let robot: Robot = read_json(&dir.join("robot.json"))?;
        check_format("robot.json", robot.format)?;
        let tolerances = [robot.tolerances.closed_form, robot.tolerances.solve];
        ensure!(
            tolerances.iter().all(|t| t.is_finite() && *t >= 0.0),
            "robot.json's tolerances must be finite and not negative"
        );
        let model: Json = read_json(&dir.join("model.min.gltf"))?;
        check_model(&model).context("model.min.gltf")?;
        check_bundle(&dir.join("bundle"), robot.bundle.as_ref())?;
        let file: CasesFile = read_json(&dir.join("cases.json"))?;
        check_format("cases.json", file.format)?;
        check_cases(&file.cases).context("cases.json")?;
        Ok(Fixture {
            id,
            robot,
            model,
            recorded_by: file.recorded_by,
            cases: file.cases,
        })
    }

    /// `case`'s id: `<robot>/<level>/<case>`.
    pub fn case_id(&self, case: &Case) -> String {
        format!("{}/{}/{}", self.id, case.level(), case.name)
    }
}

/// Every robot folder under `root/robots`, sorted by name. Hidden entries,
/// whose names start with `.` (a `.gitkeep` holding an empty folder), are
/// skipped; anything else must be a folder.
pub(crate) fn robot_dirs(root: &Path) -> Result<Vec<PathBuf>> {
    let robots = root.join("robots");
    let mut dirs = Vec::new();
    for entry in fs::read_dir(&robots).with_context(|| format!("reading {}", robots.display()))? {
        let entry = entry?;
        if entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        let path = entry.path();
        ensure!(path.is_dir(), "{} is not a robot's folder", path.display());
        dirs.push(path);
    }
    dirs.sort();
    Ok(dirs)
}

pub(crate) fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T> {
    let bytes = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_slice(&bytes).with_context(|| format!("parsing {}", path.display()))
}

pub(crate) fn check_format(file: &str, format: u32) -> Result<()> {
    ensure!(
        format == FORMAT,
        "{file} is in format {format}, and this harness reads format {FORMAT}"
    );
    Ok(())
}

/// Checks a fixture's model, a glTF document: a JSON object in which no
/// buffer and no image points to data, a file or a `data:` URI. A fixture
/// keeps no mesh or texture data, so no third-party geometry enters a
/// fixtures repo. Buffer declarations, their data dropped, may stay.
fn check_model(model: &Json) -> Result<()> {
    ensure!(model.is_object(), "a glTF document is a JSON object");
    for (field, item) in [("buffers", "buffer"), ("images", "image")] {
        let items = model[field].as_array().into_iter().flatten();
        if let Some(i) = items.into_iter().position(|it| it.get("uri").is_some()) {
            bail!("its {item} {i} points to data; a fixture keeps no mesh or texture data");
        }
    }
    Ok(())
}

/// Checks that the `bundle/` folder `folder` is there exactly when
/// `robot.json` names a bundle, and that each guest it pins is there with
/// the pinned SHA-256: a guest that differs from its pin fails the load, so a
/// fixture never runs code other than what recorded its cases.
fn check_bundle(folder: &Path, bundle: Option<&Bundle>) -> Result<()> {
    let Some(bundle) = bundle else {
        ensure!(
            !folder.exists(),
            "the folder holds bundle/, and robot.json names no bundle"
        );
        return Ok(());
    };
    ensure!(
        folder.is_dir(),
        "robot.json names a bundle, and the folder holds no bundle/"
    );
    ensure!(
        !bundle.guests.is_empty(),
        "robot.json's bundle pins no guest"
    );
    for guest in &bundle.guests {
        let path = Path::new(&guest.path);
        ensure!(
            !guest.path.is_empty() && path.components().all(|c| matches!(c, Component::Normal(_))),
            "guest `{}`: a path under bundle/ has no `.`, `..` or root",
            guest.path
        );
        let bytes = fs::read(folder.join(path))
            .with_context(|| format!("guest `{}`: reading bundle/{}", guest.path, guest.path))?;
        let sha256: String = Sha256::digest(&bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        ensure!(
            sha256 == guest.sha256,
            "guest `{}`: its SHA-256 is {sha256}, and robot.json pins {}",
            guest.path,
            guest.sha256
        );
    }
    Ok(())
}

fn check_cases(cases: &[Case]) -> Result<()> {
    let mut names = BTreeSet::new();
    for case in cases {
        let id = format!("{}/{}", case.level(), case.name);
        ensure!(
            !case.name.is_empty() && !case.name.contains('/'),
            "case `{id}`: a name is not empty and holds no `/`"
        );
        ensure!(
            names.insert((case.level(), case.name.as_str())),
            "two cases are `{id}`"
        );
        if case.level() == Level::Static {
            let [step] = case.steps.as_slice() else {
                bail!("case `{id}`: a static case has no steps");
            };
            ensure!(
                step.name.is_none(),
                "case `{id}`: a static case has no steps"
            );
            ensure!(
                step.inputs.is_null(),
                "case `{id}`: a static case has no inputs"
            );
            ensure!(
                case.period.is_none(),
                "case `{id}`: a static case has no period"
            );
        }
        if let Some(period) = case.period {
            ensure!(
                period.is_finite() && period > 0.0,
                "case `{id}`: a period is a positive number of seconds"
            );
        }
        if let [step] = case.steps.as_slice() {
            if step.name.is_none() {
                ensure!(
                    !step.outputs.is_empty(),
                    "case `{id}`: a case records at least one output"
                );
                check_outputs(&id, &step.outputs)?;
                continue;
            }
        }
        ensure!(
            case.period.is_some(),
            "case `{id}`: a case with steps gives the period of its ticks"
        );
        let mut steps = BTreeSet::new();
        for step in &case.steps {
            ensure!(step.ticks > 0, "case `{id}`: a step runs at least one tick");
            match &step.name {
                Some(name) => {
                    let at = format!("{id}@{name}");
                    ensure!(
                        !name.is_empty() && !name.contains('/') && !name.contains('@'),
                        "case `{at}`: a step's name is not empty and holds no `/` or `@`"
                    );
                    ensure!(steps.insert(name), "case `{id}`: two steps are `{name}`");
                    ensure!(
                        !step.outputs.is_empty(),
                        "case `{at}`: a named step records outputs"
                    );
                    check_outputs(&at, &step.outputs)?;
                }
                None => ensure!(
                    step.outputs.is_empty(),
                    "case `{id}`: a step that records outputs is named"
                ),
            }
        }
        ensure!(
            !steps.is_empty(),
            "case `{id}`: a case with steps records the outputs of at least one"
        );
    }
    Ok(())
}

/// Checks that each output of the step `id` is recorded under one value
/// kind.
fn check_outputs(id: &str, outputs: &Outputs) -> Result<()> {
    let mut keys = BTreeSet::new();
    for key in outputs.values().flat_map(BTreeMap::keys) {
        ensure!(
            keys.insert(key),
            "case `{id}`: output `{key}` is recorded under two value kinds"
        );
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn hidden_entries_of_robots_are_skipped() {
        let root = tempfile::tempdir().unwrap();
        let robots = root.path().join("robots");
        fs::create_dir_all(robots.join("arm")).unwrap();
        fs::write(robots.join(".gitkeep"), "").unwrap();
        assert_eq!(robot_dirs(root.path()).unwrap(), [robots.join("arm")]);

        fs::write(robots.join("notes.txt"), "").unwrap();
        let error = robot_dirs(root.path()).unwrap_err().to_string();
        assert!(error.contains("is not a robot's folder"), "{error}");
    }

    #[test]
    fn a_model_keeps_no_data() {
        let model = json!({"asset": {"version": "2.0"}, "buffers": [{"byteLength": 64}]});
        assert!(check_model(&model).is_ok());

        let pointing =
            json!({"buffers": [{"byteLength": 64}, {"byteLength": 8, "uri": "data.bin"}]});
        let error = check_model(&pointing).unwrap_err().to_string();
        assert!(error.contains("buffer 1 points to data"), "{error}");

        let textured = json!({"images": [{"uri": "data:image/png;base64,AAAA"}]});
        let error = check_model(&textured).unwrap_err().to_string();
        assert!(error.contains("image 0 points to data"), "{error}");

        let error = check_model(&json!([])).unwrap_err().to_string();
        assert!(error.contains("a JSON object"), "{error}");
    }

    #[test]
    fn a_bundle_holds_its_guests_as_pinned() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("bundle");
        assert!(check_bundle(&folder, None).is_ok());

        let bundle = |path: &str, sha256: &str| -> Bundle {
            serde_json::from_value(json!({"guests": [{
                "path": path, "source": "semio-ai/arm@0123abc", "version": "1.0.0", "sha256": sha256
            }]}))
            .unwrap()
        };
        // A SHA-256 that no file here has.
        let pin = "b8a4f20d2d4ee6c2cdc4d1b0cf8c6e3b6b0c8a4ee0d3c22ab36a25f1a3b8dc9a";
        let error = check_bundle(&folder, Some(&bundle("arm.wasm", pin))).unwrap_err();
        assert!(error.to_string().contains("holds no bundle/"), "{error}");

        fs::create_dir_all(folder.join("guest-1")).unwrap();
        fs::write(folder.join("guest-1/arm.wasm"), "guest").unwrap();
        let error = check_bundle(&folder, None).unwrap_err();
        assert!(error.to_string().contains("names no bundle"), "{error}");

        let sha256: String = Sha256::digest(b"guest")
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert!(check_bundle(&folder, Some(&bundle("guest-1/arm.wasm", &sha256))).is_ok());

        let error = check_bundle(&folder, Some(&bundle("guest-1/arm.wasm", pin))).unwrap_err();
        assert!(error.to_string().contains("robot.json pins"), "{error}");

        let error = check_bundle(
            &folder,
            Some(&bundle("../bundle/guest-1/arm.wasm", &sha256)),
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("no `.`, `..` or root"),
            "{error}"
        );

        let none: Bundle = serde_json::from_value(json!({"guests": []})).unwrap();
        let error = check_bundle(&folder, Some(&none)).unwrap_err();
        assert!(error.to_string().contains("pins no guest"), "{error}");
    }

    #[test]
    fn cases_are_named_once_and_record_each_output_once() {
        let case = |level: &str, name: &str, outputs: Json| -> Case {
            serde_json::from_value(json!({"level": level, "name": name, "outputs": outputs}))
                .unwrap()
        };
        let one = json!({"exact": {"a": 1}});
        assert!(check_cases(&[
            case("static", "chains", one.clone()),
            case("rig", "chains", one.clone())
        ])
        .is_ok());

        let error = check_cases(&[case("rig", "a", one.clone()), case("rig", "a", one.clone())]);
        assert!(error
            .unwrap_err()
            .to_string()
            .contains("two cases are `rig/a`"));

        let twice = json!({"exact": {"a": 1}, "solve": {"a": 1.0}});
        let error = check_cases(&[case("rig", "a", twice)])
            .unwrap_err()
            .to_string();
        assert!(error.contains("under two value kinds"), "{error}");

        let mut fed = case("static", "keys", one);
        fed.steps[0].inputs = json!({"x": 1});
        let error = check_cases(&[fed]).unwrap_err().to_string();
        assert!(error.contains("no inputs"), "{error}");
    }

    #[test]
    fn a_static_case_is_named_for_its_kind() {
        let kind = |level: &str, name: &str| {
            serde_json::from_value::<Case>(json!({
                "level": level, "name": name, "outputs": {"exact": {"a": 1}}
            }))
            .map(|case| (case.kind, case.level()))
            .map_err(|error| error.to_string())
        };
        assert_eq!(kind("static", "chains"), Ok((Kind::Chains, Level::Static)));
        assert_eq!(kind("static", "model"), Ok((Kind::Model, Level::Static)));
        assert_eq!(kind("static", "keys"), Ok((Kind::Keys, Level::Static)));
        assert_eq!(kind("rig", "reach"), Ok((Kind::Rig, Level::Rig)));
        assert_eq!(kind("limits", "chains"), Ok((Kind::Limits, Level::Limits)));
        assert_eq!(
            kind("post-hal", "middle"),
            Ok((Kind::PostHal, Level::PostHal))
        );
        let error = kind("static", "chain").unwrap_err();
        assert!(
            error.contains("case `static/chain`: a static case is `chains`, `model` or `keys`"),
            "{error}"
        );
    }

    /// A rig case from `case`'s JSON, its level and name added.
    fn stepped(case: Json) -> std::result::Result<Case, serde_json::Error> {
        let mut case = case;
        case["level"] = json!("rig");
        case["name"] = json!("reach");
        serde_json::from_value(case)
    }

    #[test]
    fn a_case_of_one_step_loads_as_a_sequence_of_one() {
        let case = stepped(json!({"inputs": {"x": 1}, "outputs": {"exact": {"a": 1}}})).unwrap();
        assert_eq!(case.period, None);
        assert_eq!(
            case.steps,
            [Step {
                inputs: json!({"x": 1}),
                ticks: 1,
                name: None,
                outputs: BTreeMap::from([(
                    ValueKind::Exact,
                    BTreeMap::from([("a".to_string(), json!(1))])
                )]),
            }]
        );
        assert!(check_cases(&[case]).is_ok());
    }

    #[test]
    fn a_case_runs_its_steps_and_records_the_named_ones() {
        let case = stepped(json!({
            "period": 0.016,
            "steps": [
                {"inputs": {"x": 1}},
                {"ticks": 30, "name": "settled", "outputs": {"solve": {"q": 0.5}}},
                {"inputs": {"x": 0}, "ticks": 2, "name": "back", "outputs": {"solve": {"q": 0.0}}}
            ]
        }))
        .unwrap();
        assert_eq!(case.period, Some(0.016));
        let ticks: Vec<_> = case.steps.iter().map(|step| step.ticks).collect();
        assert_eq!(ticks, [1, 30, 2]);
        let names: Vec<_> = case.steps.iter().map(|step| step.name.as_deref()).collect();
        assert_eq!(names, [None, Some("settled"), Some("back")]);
        assert!(check_cases(&[case]).is_ok());
    }

    #[test]
    fn a_case_has_its_outputs_or_its_steps() {
        let steps = json!([{"name": "end", "outputs": {"exact": {"a": 1}}}]);
        for (case, says) in [
            (
                json!({"outputs": {"exact": {"a": 1}}, "steps": steps}),
                "not both",
            ),
            (json!({"inputs": {"x": 1}, "steps": steps}), "in them"),
            (json!({"inputs": {"x": 1}}), "outputs, or steps"),
        ] {
            let error = stepped(case).unwrap_err().to_string();
            assert!(error.contains(says), "{error}");
        }
    }

    #[test]
    fn steps_are_timed_named_and_recorded() {
        let check = |case: Json| check_cases(&[stepped(case).unwrap()]).map_err(|e| e.to_string());
        let end = json!({"name": "end", "outputs": {"exact": {"a": 1}}});
        for (case, says) in [
            (json!({"steps": [end]}), "period of its ticks"),
            (json!({"period": 0, "steps": [end]}), "positive number"),
            (
                json!({"period": 0.01, "steps": [{"ticks": 0}, end]}),
                "at least one tick",
            ),
            (json!({"period": 0.01, "steps": [end, end]}), "two steps"),
            (
                json!({"period": 0.01, "steps": [{"outputs": {"exact": {"a": 1}}}, end]}),
                "is named",
            ),
            (
                json!({"period": 0.01, "steps": [{"name": "end"}]}),
                "records outputs",
            ),
            (
                json!({"period": 0.01, "steps": [{"name": "a/b", "outputs": {"exact": {"a": 1}}}]}),
                "no `/` or `@`",
            ),
            (
                json!({"period": 0.01, "steps": [{"inputs": {"x": 1}}]}),
                "at least one",
            ),
            (
                json!({"period": 0.01, "steps": [
                    {"name": "end", "outputs": {"exact": {"a": 1}, "solve": {"a": 1.0}}}
                ]}),
                "`rig/reach@end`: output `a` is recorded under two value kinds",
            ),
        ] {
            let error = check(case).unwrap_err();
            assert!(error.contains(says), "{error}");
        }
    }

    #[test]
    fn a_static_case_has_one_step_and_no_period() {
        let static_case = |case: Json| -> Case {
            let mut case = case;
            case["level"] = json!("static");
            case["name"] = json!("model");
            serde_json::from_value(case).unwrap()
        };
        let error = check_cases(&[static_case(json!({
            "period": 0.01, "outputs": {"exact": {"a": 1}}
        }))])
        .unwrap_err()
        .to_string();
        assert!(error.contains("no period"), "{error}");
        let error = check_cases(&[static_case(json!({
            "steps": [{"name": "a", "outputs": {"exact": {"a": 1}}}]
        }))])
        .unwrap_err()
        .to_string();
        assert!(error.contains("no steps"), "{error}");
    }
}
