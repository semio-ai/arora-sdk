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
    /// The glTF JSON of `model.min.glb`.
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

/// One recorded case: inputs, and what the robot gave for them.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Case {
    pub level: Level,
    /// Unique within its level; it never holds a `/`.
    pub name: String,
    /// What the case feeds the robot, in the shape its level and name
    /// define; `null` for a static case.
    #[serde(default)]
    pub inputs: Json,
    /// What the robot gave.
    pub outputs: Outputs,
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
    /// The fixture in `dir`: its `robot.json`, `model.min.glb` and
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
        let path = dir.join("model.min.glb");
        let glb = fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
        let model = model_json(&glb).context("model.min.glb")?;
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
        format!("{}/{}/{}", self.id, case.level, case.name)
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

/// The glTF JSON of a fixture's model.
///
/// The model must be a binary glTF holding its JSON chunk alone, with no
/// buffer pointing to data: a fixture keeps no mesh or texture data, so no
/// third-party geometry enters a fixtures repo. Buffer declarations, their
/// data dropped, may stay.
pub(crate) fn model_json(glb: &[u8]) -> Result<Json> {
    ensure!(glb.len() >= 20 && &glb[..4] == b"glTF", "not a binary glTF");
    let word = |at: usize| u32::from_le_bytes(glb[at..at + 4].try_into().unwrap()) as usize;
    ensure!(word(4) == 2, "glTF version {}, not 2", word(4));
    ensure!(
        word(8) == glb.len(),
        "its header gives {} bytes, and it has {}",
        word(8),
        glb.len()
    );
    ensure!(&glb[16..20] == b"JSON", "its first chunk is not JSON");
    let end = 20 + word(12);
    ensure!(end <= glb.len(), "its JSON chunk runs past its end");
    ensure!(
        end == glb.len(),
        "it holds binary data after its JSON; a fixture keeps the JSON alone"
    );
    let json: Json = serde_json::from_slice(&glb[20..end]).context("its JSON does not parse")?;
    let buffers = json["buffers"].as_array().into_iter().flatten();
    if let Some(i) = buffers
        .into_iter()
        .position(|buffer| buffer.get("uri").is_some())
    {
        bail!("its buffer {i} points to data; a fixture keeps no buffer data");
    }
    Ok(json)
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
        let id = format!("{}/{}", case.level, case.name);
        ensure!(
            !case.name.is_empty() && !case.name.contains('/'),
            "case `{id}`: a name is not empty and holds no `/`"
        );
        ensure!(
            names.insert((case.level, case.name.as_str())),
            "two cases are `{id}`"
        );
        ensure!(
            case.level != Level::Static || case.inputs.is_null(),
            "case `{id}`: a static case has no inputs"
        );
        let mut keys = BTreeSet::new();
        for key in case.outputs.values().flat_map(BTreeMap::keys) {
            ensure!(
                keys.insert(key),
                "case `{id}`: output `{key}` is recorded under two value kinds"
            );
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;

    /// `json` as a binary glTF holding its JSON chunk alone.
    pub(crate) fn glb(json: &Json) -> Vec<u8> {
        let mut text = serde_json::to_vec(json).unwrap();
        while !text.len().is_multiple_of(4) {
            text.push(b' ');
        }
        let mut glb = b"glTF".to_vec();
        glb.extend(2u32.to_le_bytes());
        glb.extend((20 + text.len() as u32).to_le_bytes());
        glb.extend((text.len() as u32).to_le_bytes());
        glb.extend(b"JSON");
        glb.extend(text);
        glb
    }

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
    fn a_model_keeps_its_json_alone() {
        let model = json!({"asset": {"version": "2.0"}, "buffers": [{"byteLength": 64}]});
        assert_eq!(model_json(&glb(&model)).unwrap(), model);

        let mut with_bin = glb(&model);
        with_bin.extend(8u32.to_le_bytes());
        with_bin.extend(b"BIN\0");
        with_bin.extend([0; 8]);
        let total = with_bin.len() as u32;
        with_bin[8..12].copy_from_slice(&total.to_le_bytes());
        let error = model_json(&with_bin).unwrap_err().to_string();
        assert!(error.contains("binary data"), "{error}");

        let pointing = json!({"buffers": [{"byteLength": 64, "uri": "data.bin"}]});
        let error = model_json(&glb(&pointing)).unwrap_err().to_string();
        assert!(error.contains("buffer 0 points to data"), "{error}");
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
            case("static", "a", one.clone()),
            case("rig", "a", one.clone())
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

        let mut fed = case("static", "a", one);
        fed.inputs = json!({"x": 1});
        let error = check_cases(&[fed]).unwrap_err().to_string();
        assert!(error.contains("no inputs"), "{error}");
    }
}
