# arora-robot-suite

The robot suite: fixtures of real robots, the cases recorded on them, and the
harness that checks Arora against those records. A change leaves a robot
unbroken when every case still gives what was recorded, within tolerance.

This crate holds the harness, the fixture format and a few synthetic
fixtures written by hand. The fixtures of Studio staging's robots live in the
private repository `semio-ai/arora-robot-fixtures`, because their data comes
from staging and arora-sdk is public. The crate is unpublished.

## Running

```bash
cargo test -p arora-robot-suite        # the unit tests, and the synthetic fixtures
ARORA_ROBOT_FIXTURES=<fixtures root> cargo test -p arora-robot-suite --test suite -- --ignored
```

The second line runs a checkout of the fixtures repository. That repository's
CI runs it against arora-sdk; arora-sdk's CI runs the synthetic fixtures
only, since its logs are public and a failing case prints the robot's data.

A run only compares: nothing in this crate writes a record.

## A fixtures root

```text
pending.json
robots/
  <robot>/
    robot.json
    model.min.glb
    cases.json
```

A robot's folder name is its id; hidden entries of `robots/`, such as a
`.gitkeep`, are skipped. Every JSON file states the format it is written in,
`"format": 1`, and the harness refuses any other.

### `robot.json`

| Field | Holds |
|---|---|
| `name` | The robot's name, as people call it |
| `family` | The family of robots it belongs to (`reachy-mini`), which a device bundle is keyed by |
| `source` | Where the fixture was taken from: `asset`, `release` (absent for a file no release holds), `contentHash`, `synced` (`YYYY-MM-DD`). Absent for a fixture written by hand |
| `layers` | What the robot has besides its inputs and HAL inputs: `rig`, `post-hal`, `physics` |
| `tolerances` | By value kind, the largest difference at which a number still matches its record: `closed-form` (default 1e-9) and `solve` (default 1e-6), in the values' own units |

### `model.min.glb`

The robot's GLB without its mesh data: node frames, `RobotData`, the rig,
limits and physical attributes stay. It is a binary glTF holding its JSON
chunk alone, and no buffer points to data; buffer declarations may stay. The
harness refuses anything else, so no third-party geometry enters a fixtures
repository.

### `cases.json`

```json
{
  "format": 1,
  "recordedBy": "hand",
  "cases": [
    {
      "level": "static",
      "name": "chains",
      "outputs": {
        "exact": { "chains": ["arm"], "chains/arm/joints": ["arm-shoulder", "arm-elbow"] },
        "closed-form": { "chains/arm/joints/arm-elbow/max": 2.5 }
      }
    }
  ]
}
```

`recordedBy` names what recorded the cases: a tool and the commit it ran, or
`hand`. Each case has:

- a `level`: what it checks;

  | Level | Checks |
  |---|---|
  | `static` | What loading the robot gives. A static case has no inputs |
  | `rig` | The robot's inputs to its HAL inputs |
  | `limits` | Limit verdicts on short trajectories, and how a refused pose resolves |
  | `post-hal` | The robot's HAL inputs to what the device sends its motors |

- a `name`, unique within its level and without `/`. A case's id is
  `<robot>/<level>/<name>`;
- `inputs`, in the shape its level and name define;
- `outputs`, by value kind, then by output key. A key is recorded under one
  kind.

  | Kind | Matches when |
  |---|---|
  | `exact` | it equals the record: ids, names, counts, verdicts |
  | `closed-form` | each number is within `tolerances.closed-form`: forward kinematics, mimic joints, limits read from the model |
  | `solve` | each number is within `tolerances.solve`: inverse kinematics, a platform's forward kinematics |

A case passes when every recorded output matches, arrays item by item and
objects field by field. Outputs the record does not hold are not compared.

### `pending.json`

```json
{
  "format": 1,
  "pending": [
    { "cases": "reachy-mini/static/chains", "reason": "Arora reads no Stewart chain's joints" }
  ]
}
```

The cases Arora does not pass yet. An entry lists a robot's cases (`<robot>`),
a level's (`<robot>/<level>`) or one (`<robot>/<level>/<case>`), and says
what Arora lacks. Entries do not overlap. A failing case that an entry lists
is pending, and the run holds. The run fails on:

- a fixture that does not load;
- a failing case that no entry lists;
- a passing case that an entry lists: the entry goes, or narrows to the cases
  that still fail, so the list only shrinks as Arora gains what it lacks;
- an entry that names no case.

## What Arora runs

`Arora` runs one case and refuses every other, naming what Arora lacks.

`static/chains` is the chains of the model's rig (the `rig` of the one node
whose `RobotData` carries one), and each serial chain's joints, as
`arora-kinematics-module` reads them:

| Output | Kind | Value |
|---|---|---|
| `chains` | exact | the rig's chain ids, in its order; empty without a rig |
| `chains/<chain>/kind` | exact | the chain's kind (`serial`) |
| `chains/<chain>/joints` | exact | its degrees of freedom, by joint id, as its path from root to tip first meets them; a mimic joint adds none |
| `chains/<chain>/joints/<joint>/min`, `max` | closed-form | the joint's limits; `null` where it states none, as for a continuous joint |
| `chains/<chain>/joints/<joint>/default` | closed-form | its default, clamped to its limits |

A rig with a chain of any other kind refuses the case.
