//! The node vocabulary as the functions of three Arora modules:
//! [`DATAFLOW`] holds the general node kinds, [`GEOMETRY`] the
//! three-vector ones, and [`KINEMATICS`] the kinematics nodes
//! ([`module_of`]).
//!
//! Each node kind is one function, named by the kind's graph-JSON name
//! (`add`, `damp`, `urdfikposition`). A node of the graph is one call of it:
//!
//! - **an input port** is a parameter of the port's name (`lhs`, `operand_0`),
//!   optional and dynamically typed: a port with no edge and no default is an
//!   absent argument, as a node of the graph reads it;
//! - **a node parameter** (`half_life`, `case_labels`) is a parameter named
//!   `param.<field>`, its value the graph's literal;
//! - **the clock** is two parameters, `t` and `dt`, in seconds or, as an
//!   unsigned integer, in nanoseconds (`arora/time`, `arora/dt`);
//! - **hidden state** (a spring's position and velocity, an IK node's last
//!   solve) is the mutable parameter `state`, which the call writes back;
//! - **the outputs** are the return value: the `out` port's value for a node
//!   with that port alone, and otherwise a structure holding every port of
//!   `ports`, each under the field [`output_field`] names, `()` for a port the
//!   evaluation left unset;
//! - `node`, the node's id in the graph, names it in an error and keys what
//!   the module keeps for it.
//!
//! Parameter ids derive from the role alone ([`input_param`],
//! [`param_field`]), so a port is one id whatever function it is a parameter
//! of. A call is evaluated by its node kind's [per-node code](crate::eval).
//!
//! Besides the node kinds, [`DATAFLOW`] has [`SELECT`], which applies an
//! edge's selector, and [`EXTERNAL`], which calls another module's function
//! as an `externalfunction` node does.
//!
//! [`DataflowNodes`] runs the functions in-process: [`DataflowNodes::bridge`]
//! wraps the device's [`CallBridge`] and answers the calls to the three
//! modules itself, passing every other call through.
use std::sync::OnceLock;

use hashbrown::HashMap;

use arora_behavior::{FunctionIndex, ModuleFunction};
use arora_types::call::{Call, CallBridge, CallError, CallResult, Callable, CallableId};
use arora_types::record::module::frozen::{Function, Parameter};
use arora_types::record::ty::{FrozenScalar, FrozenTy, PrimitiveKind};
use arora_types::record::{FrozenReference, Version};
use arora_types::value::Value;
use arora_types::value::{Structure, StructureField};
use uuid::Uuid;

use crate::eval::context::{
    DampState, NodeRuntimeState, SlewState, SpawnRequest, SpawnState, SpringState, TaskRunState,
};
use crate::eval::plan::{input_layout, layout_of, PortLayout, VariadicRange};
use crate::eval::value_layout::flatten_numeric;
use crate::eval::{eval_node, Context, NodeFunctions};
use crate::kind::Kind;
use crate::params::Params;
use crate::ports::ports;
use crate::select::{Selector, SelectorSegment};

/// A module whose functions this crate defines: its id and its name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Module {
    pub id: Uuid,
    pub name: &'static str,
}

/// The general node kinds, [`SELECT`] and [`EXTERNAL`].
pub const DATAFLOW: Module = Module {
    id: Uuid::from_u128(0x6461_7461_666c_6f77_0000_0000_0000_0001),
    name: "@arora/dataflow",
};

/// The three-vector node kinds: `vec3cross`, the cross product of two
/// operands of three numbers each, returned in the first operand's form. When
/// an operand is not three numbers, the result is NaN in that form: the
/// second operand's when the first is not numeric, and a `vec3` when neither
/// is.
pub const GEOMETRY: Module = Module {
    id: Uuid::from_u128(0x6765_6f6d_6574_7279_0000_0000_0000_0001),
    name: "@arora/geometry",
};

/// The kinematics nodes: `inversekinematics` and the URDF nodes.
pub const KINEMATICS: Module = Module {
    id: Uuid::from_u128(0x6b69_6e65_6d61_7469_6373_0000_0000_0001),
    name: "@arora/kinematics",
};

/// The three modules.
pub const MODULES: [Module; 3] = [DATAFLOW, GEOMETRY, KINEMATICS];

/// The module `kind`'s function belongs to.
pub fn module_of(kind: &Kind) -> Module {
    match kind {
        Kind::Vec3Cross => GEOMETRY,
        Kind::InverseKinematics | Kind::UrdfIkPosition | Kind::UrdfIkPose | Kind::UrdfFk => {
            KINEMATICS
        }
        _ => DATAFLOW,
    }
}

/// Whether `module` is one of the three modules.
fn is_own(module: Option<Uuid>) -> bool {
    module.is_some_and(|module| MODULES.iter().any(|own| own.id == module))
}

/// How many ports of a variadic group (`operand_0` … `operand_63`) a function
/// declares.
pub const VARIADIC_PORTS: usize = 64;

/// An id the three modules share, for `role`: a parameter, a field of the
/// structure a multi-port node returns, or one of [`DATAFLOW`]'s own
/// functions.
fn derived(role: &str) -> Uuid {
    Uuid::new_v5(&DATAFLOW.id, role.as_bytes())
}

/// The graph-JSON name of `kind`, the name of its function.
pub fn kind_name(kind: &Kind) -> String {
    match serde_json::to_value(kind) {
        Ok(serde_json::Value::String(name)) => name,
        _ => format!("{kind:?}").to_lowercase(),
    }
}

/// Every node kind, in the order the format lists them.
pub const KINDS: &[Kind] = &[
    Kind::Constant,
    Kind::Slider,
    Kind::MultiSlider,
    Kind::Add,
    Kind::Subtract,
    Kind::Multiply,
    Kind::Divide,
    Kind::Power,
    Kind::Log,
    Kind::Abs,
    Kind::Modulo,
    Kind::Sqrt,
    Kind::Sign,
    Kind::Min,
    Kind::Max,
    Kind::Round,
    Kind::Sin,
    Kind::Cos,
    Kind::Tan,
    Kind::Time,
    Kind::Oscillator,
    Kind::Spring,
    Kind::Damp,
    Kind::Slew,
    Kind::And,
    Kind::Or,
    Kind::Not,
    Kind::Xor,
    Kind::GreaterThan,
    Kind::LessThan,
    Kind::Equal,
    Kind::NotEqual,
    Kind::If,
    Kind::Case,
    Kind::Clamp,
    Kind::Remap,
    Kind::CenteredRemap,
    Kind::PiecewiseRemap,
    Kind::Vec3Cross,
    Kind::VectorConstant,
    Kind::VectorAdd,
    Kind::VectorSubtract,
    Kind::VectorMultiply,
    Kind::VectorScale,
    Kind::VectorNormalize,
    Kind::VectorDot,
    Kind::VectorLength,
    Kind::VectorIndex,
    Kind::Join,
    Kind::Split,
    Kind::VectorMin,
    Kind::VectorMax,
    Kind::VectorMean,
    Kind::VectorMedian,
    Kind::VectorMode,
    Kind::ToVector,
    Kind::FromVector,
    Kind::SimpleNoise,
    Kind::PerlinNoise,
    Kind::SimplexNoise,
    Kind::WeightedSumVector,
    Kind::DefaultBlend,
    Kind::BlendWeightedAverage,
    Kind::BlendAdditive,
    Kind::BlendMultiply,
    Kind::BlendWeightedOverlay,
    Kind::BlendWeightedAverageOverlay,
    Kind::BlendMax,
    Kind::InverseKinematics,
    Kind::UrdfIkPosition,
    Kind::UrdfIkPose,
    Kind::UrdfFk,
    Kind::BuildRecord,
    Kind::ReadRecord,
    Kind::SwitchRecord,
    Kind::MergeRecord,
    Kind::SplitRecord,
    Kind::MathMultRecord,
    Kind::MathAddRecord,
    Kind::MathDivRecord,
    Kind::MathSubRecord,
    Kind::ExternalFunction,
    Kind::TaskRun,
    Kind::Spawn,
];

/// The id of the function a node of `kind` calls.
pub fn function_id(kind: &Kind) -> Uuid {
    static IDS: OnceLock<HashMap<Kind, Uuid>> = OnceLock::new();
    let derive = |kind: &Kind| {
        Uuid::new_v5(
            &module_of(kind).id,
            format!("function:{}", kind_name(kind)).as_bytes(),
        )
    };
    IDS.get_or_init(|| {
        KINDS
            .iter()
            .map(|kind| (kind.clone(), derive(kind)))
            .collect()
    })
    .get(kind)
    .copied()
    .unwrap_or_else(|| derive(kind))
}

/// The id of the input port `port`, as a parameter of any function.
pub fn input_param(port: &str) -> Uuid {
    static IDS: OnceLock<HashMap<String, Uuid>> = OnceLock::new();
    IDS.get_or_init(|| {
        input_ports()
            .iter()
            .map(|port| (port.clone(), derived(&format!("in:{port}"))))
            .collect()
    })
    .get(port)
    .copied()
    .unwrap_or_else(|| derived(&format!("in:{port}")))
}

/// The id of the input port `in`.
fn in_param() -> Uuid {
    static ID: OnceLock<Uuid> = OnceLock::new();
    *ID.get_or_init(|| input_param("in"))
}

/// The id of the node parameter `field` (a [`Params`] field), as a
/// parameter of any function.
pub fn param_field(field: &str) -> Uuid {
    static IDS: OnceLock<HashMap<&'static str, Uuid>> = OnceLock::new();
    IDS.get_or_init(|| {
        FIELDS
            .iter()
            .map(|(field, _)| (*field, derived(&format!("param:{field}"))))
            .collect()
    })
    .get(field)
    .copied()
    .unwrap_or_else(|| derived(&format!("param:{field}")))
}

/// The field id of the output port `port` in the structure a multi-port
/// node returns.
pub fn output_field(port: &str) -> Uuid {
    derived(&format!("out:{port}"))
}

/// The structure id of a multi-port node's outputs.
pub fn outputs_structure() -> Uuid {
    static ID: OnceLock<Uuid> = OnceLock::new();
    *ID.get_or_init(|| derived("structure:outputs"))
}

/// The parameter holding a stateful node's state, which a call writes back.
pub fn state_param() -> Uuid {
    static ID: OnceLock<Uuid> = OnceLock::new();
    *ID.get_or_init(|| derived("state"))
}

/// The parameter holding the graph's time.
pub fn time_param() -> Uuid {
    static ID: OnceLock<Uuid> = OnceLock::new();
    *ID.get_or_init(|| derived("t"))
}

/// The parameter holding the step's duration.
pub fn dt_param() -> Uuid {
    static ID: OnceLock<Uuid> = OnceLock::new();
    *ID.get_or_init(|| derived("dt"))
}

/// The parameter listing a multi-port node's output ports, in order.
pub fn ports_param() -> Uuid {
    static ID: OnceLock<Uuid> = OnceLock::new();
    *ID.get_or_init(|| derived("ports"))
}

/// The parameter holding the node's id in the graph.
pub fn node_param() -> Uuid {
    static ID: OnceLock<Uuid> = OnceLock::new();
    *ID.get_or_init(|| derived("node"))
}

/// The parameter of [`SELECT`] holding the selector, as an array of field
/// names (strings) and indices (`u64`).
pub fn selector_param() -> Uuid {
    static ID: OnceLock<Uuid> = OnceLock::new();
    *ID.get_or_init(|| derived("selector"))
}

/// The function applying an edge's selector to the value it reads:
/// `select(in, selector)`.
pub fn select_function() -> Uuid {
    static ID: OnceLock<Uuid> = OnceLock::new();
    *ID.get_or_init(|| derived("function:select"))
}

/// The name of [`select_function`].
pub const SELECT: &str = "select";

/// The function an `externalfunction` node calls: it calls the function
/// `param.function` with its `args_<i>` inputs as the parameters
/// `param.param_ids` names, and returns what it returns.
pub fn external_function() -> Uuid {
    static ID: OnceLock<Uuid> = OnceLock::new();
    *ID.get_or_init(|| derived("function:external"))
}

/// The name of [`external_function`].
pub const EXTERNAL: &str = "external";

/// The fixed input ports the functions declare: every port a node kind's
/// signature names or its evaluation reads.
const FIXED_INPUTS: &[&str] = &[
    "a",
    "args",
    "b",
    "base",
    "baseline",
    "cond",
    "default",
    "else",
    "exp",
    "fallback",
    "frequency",
    "in",
    "in_max",
    "in_min",
    "in_anchor",
    "in_high",
    "in_low",
    "index",
    "input_breakpoints",
    "joints",
    "lhs",
    "masks",
    "max",
    "max_effective_weight",
    "min",
    "offset",
    "out_anchor",
    "out_high",
    "out_low",
    "out_max",
    "out_min",
    "output_breakpoints",
    "phase",
    "rhs",
    "scalar",
    "seed",
    "selector",
    "switch",
    "target_pos",
    "target_rot",
    "then",
    "theta",
    "total_weight",
    "total_weighted_sum",
    "v",
    "value",
    "values",
    "weights",
    "when",
    "x",
    "y",
];

/// A [`Params`] field: its name and how its value is a [`Value`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FieldKind {
    /// Any value, as it is.
    Value,
    /// `f32`, for a field that is not optional.
    F32,
    OptF32,
    OptU32,
    OptBool,
    OptString,
    /// `Vec<f32>`, as `ArrayF32`.
    OptVecF32,
    /// `Vec<String>`, as `ArrayString`.
    OptVecString,
    /// A uuid, as its string.
    OptUuid,
    /// Uuids, as `ArrayString`.
    OptVecUuid,
    /// A rounding mode, as its JSON name.
    OptRoundMode,
    /// Any other serde value, as its JSON text.
    OptJson,
}

const FIELDS: &[(&str, FieldKind)] = &[
    ("value", FieldKind::Value),
    ("frequency", FieldKind::OptF32),
    ("phase", FieldKind::OptF32),
    ("min", FieldKind::F32),
    ("max", FieldKind::F32),
    ("x", FieldKind::OptF32),
    ("y", FieldKind::OptF32),
    ("z", FieldKind::OptF32),
    ("in_min", FieldKind::OptF32),
    ("in_max", FieldKind::OptF32),
    ("out_min", FieldKind::OptF32),
    ("out_max", FieldKind::OptF32),
    ("round_mode", FieldKind::OptRoundMode),
    ("clamp", FieldKind::OptBool),
    ("in_low", FieldKind::OptF32),
    ("in_anchor", FieldKind::OptF32),
    ("in_high", FieldKind::OptF32),
    ("out_low", FieldKind::OptF32),
    ("out_anchor", FieldKind::OptF32),
    ("out_high", FieldKind::OptF32),
    ("bone1", FieldKind::OptF32),
    ("bone2", FieldKind::OptF32),
    ("bone3", FieldKind::OptF32),
    ("urdf_xml", FieldKind::OptString),
    ("root_link", FieldKind::OptString),
    ("tip_link", FieldKind::OptString),
    ("seed", FieldKind::OptVecF32),
    ("weights", FieldKind::OptVecF32),
    ("max_iters", FieldKind::OptU32),
    ("tol_pos", FieldKind::OptF32),
    ("tol_rot", FieldKind::OptF32),
    ("joint_defaults", FieldKind::OptJson),
    ("index", FieldKind::OptF32),
    ("sizes", FieldKind::OptVecF32),
    ("noise_seed", FieldKind::OptF32),
    ("octaves", FieldKind::OptF32),
    ("lacunarity", FieldKind::OptF32),
    ("persistence", FieldKind::OptF32),
    ("stiffness", FieldKind::OptF32),
    ("damping", FieldKind::OptF32),
    ("mass", FieldKind::OptF32),
    ("half_life", FieldKind::OptF32),
    ("max_rate", FieldKind::OptF32),
    ("case_labels", FieldKind::OptVecString),
    ("record_keys", FieldKind::OptVecString),
    ("keys", FieldKind::OptString),
    ("function", FieldKind::OptUuid),
    ("param_ids", FieldKind::OptVecUuid),
    ("module", FieldKind::OptUuid),
    ("spawn_on_load", FieldKind::OptBool),
];

/// What a parameter id stands for in a call.
#[derive(Clone, Debug)]
enum Role {
    /// The input port at this index of [`input_ports`].
    Input(usize),
    Field(usize),
    State,
    Time,
    Dt,
    Ports,
    Node,
    Selector,
}

/// Every parameter id's role.
fn roles() -> &'static HashMap<Uuid, Role> {
    static ROLES: OnceLock<HashMap<Uuid, Role>> = OnceLock::new();
    ROLES.get_or_init(|| {
        let mut roles = HashMap::new();
        for (at, port) in input_ports().iter().enumerate() {
            roles.insert(input_param(port), Role::Input(at));
        }
        for (at, (field, _)) in FIELDS.iter().enumerate() {
            roles.insert(param_field(field), Role::Field(at));
        }
        roles.insert(state_param(), Role::State);
        roles.insert(time_param(), Role::Time);
        roles.insert(dt_param(), Role::Dt);
        roles.insert(ports_param(), Role::Ports);
        roles.insert(node_param(), Role::Node);
        roles.insert(selector_param(), Role::Selector);
        roles
    })
}

/// The kinds by function id.
fn kinds() -> &'static HashMap<Uuid, Kind> {
    static KINDS_BY_ID: OnceLock<HashMap<Uuid, Kind>> = OnceLock::new();
    KINDS_BY_ID.get_or_init(|| {
        KINDS
            .iter()
            .map(|kind| (function_id(kind), kind.clone()))
            .collect()
    })
}

/// The kind whose function is `function`.
pub fn kind_of(function: Uuid) -> Option<&'static Kind> {
    kinds().get(&function)
}

/// The variadic input group of `kind`, if it has one.
fn variadic_input(kind: &Kind) -> Option<&'static str> {
    ports(kind).variadic_inputs.map(|group| group.id)
}

/// The ports of a variadic group a function declares: the bare group name,
/// and `<group>_<i>` for every `i` below [`VARIADIC_PORTS`].
fn variadic_ports(group: &str) -> impl Iterator<Item = String> + '_ {
    std::iter::once(group.to_string())
        .chain((0..VARIADIC_PORTS).map(move |i| format!("{group}_{i}")))
}

/// Every input port some function declares, sorted.
fn input_ports() -> &'static [String] {
    static PORTS: OnceLock<Vec<String>> = OnceLock::new();
    PORTS.get_or_init(|| {
        let mut ports: Vec<String> = FIXED_INPUTS.iter().map(|port| port.to_string()).collect();
        for kind in KINDS {
            let declared = crate::ports::ports(kind);
            ports.extend(declared.inputs.iter().map(|port| port.to_string()));
            if let Some(group) = declared.variadic_inputs {
                ports.extend(variadic_ports(group.id));
            }
        }
        ports.sort();
        ports.dedup();
        assert!(
            ports.len() <= PORT_SET_BITS,
            "{} input ports, past the {PORT_SET_BITS} a port set holds",
            ports.len()
        );
        ports
    })
}

/// How many input ports a [`PortSet`] holds.
const PORT_SET_BITS: usize = 1024;

/// A set of input ports, by their index in [`input_ports`]: what a call
/// passes, which decides its input layout.
type PortSet = [u64; PORT_SET_BITS / 64];

/// The input ports `kind`'s function declares, in order: its own fixed
/// ports ([`ports`]), every other fixed port, then its variadic group.
pub fn declared_inputs(kind: &Kind) -> Vec<String> {
    let mut ports: Vec<String> = ports(kind)
        .inputs
        .iter()
        .map(|port| port.to_string())
        .collect();
    for port in FIXED_INPUTS {
        if !ports.iter().any(|known| known == port) {
            ports.push(port.to_string());
        }
    }
    if let Some(group) = variadic_input(kind) {
        ports.extend(variadic_ports(group));
    }
    ports
}

/// The input ports `kind`'s function declares, as a set.
pub fn declares_input(kind: &Kind, port: &str) -> bool {
    static DECLARED: OnceLock<HashMap<Kind, std::collections::HashSet<String>>> = OnceLock::new();
    DECLARED
        .get_or_init(|| {
            KINDS
                .iter()
                .map(|kind| (kind.clone(), declared_inputs(kind).into_iter().collect()))
                .collect()
        })
        .get(kind)
        .is_some_and(|ports| ports.contains(port))
}

/// Whether a node of `kind` keeps state from one call to the next in its
/// `state` parameter.
pub fn is_stateful(kind: &Kind) -> bool {
    matches!(
        kind,
        Kind::Spring
            | Kind::Damp
            | Kind::Slew
            | Kind::UrdfIkPosition
            | Kind::UrdfIkPose
            | Kind::TaskRun
            | Kind::Spawn
    )
}

/// Whether a node of `kind` reads the graph's time.
pub fn reads_time(kind: &Kind) -> bool {
    matches!(kind, Kind::Time | Kind::Oscillator)
}

/// Whether a node of `kind` reads the step's duration.
pub fn reads_dt(kind: &Kind) -> bool {
    matches!(kind, Kind::Spring | Kind::Damp | Kind::Slew)
}

/// Where the importer places a graph node on the tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Placement {
    /// A detached call: it runs when what it outputs is read, once per
    /// tick, and only when its arguments changed.
    Detached,
    /// A leaf under the root, ticked at every tick: a node that acts each
    /// time it is evaluated.
    Attached,
    /// Not on the tree: a call to a function that returns nothing and
    /// writes nothing back, so nothing could read the node.
    Ignored,
}

/// Where a tree places a node of `kind` with the parameters `params`,
/// reading the description `functions` gives of a function it calls in
/// another module.
///
/// A task run and a spawn are control, ticked at every tick. A call to
/// another module (`externalfunction`) is ignored when its function returns
/// nothing and has no mutable parameter, and ticked at every tick
/// otherwise, as Vizij calls it. It is not a detached call: a module's
/// function may keep state its arguments do not show (the animation
/// module's `step(dt)` advances its players by the same `dt` every frame),
/// and a detached call does not run again for arguments it has seen. A
/// function's description states no such effect.
///
/// Every other node is a detached call: the node vocabulary's functions
/// compute their outputs from their arguments, their state included.
pub fn placement(kind: &Kind, params: &Params, functions: &FunctionIndex) -> Placement {
    match kind {
        Kind::TaskRun | Kind::Spawn => Placement::Attached,
        Kind::ExternalFunction => {
            let Some(described) = params.function.and_then(|id| functions.get(&id)) else {
                return Placement::Attached;
            };
            let function = &described.function;
            let returns = !matches!(
                function.return_ty.as_primitive(),
                Some(primitive) if primitive.kind == PrimitiveKind::Unit
            );
            let writes_back = function.parameters.values().any(|p| p.mutable);
            if !returns && !writes_back {
                Placement::Ignored
            } else {
                Placement::Attached
            }
        }
        _ => Placement::Detached,
    }
}

/// A dynamically typed value: the well-known key-value type, an opaque bag
/// of values.
fn dynamic() -> FrozenTy {
    FrozenTy::FrozenScalar(FrozenScalar {
        reference: FrozenReference {
            id: *arora_types::ty::KEY_VALUE_ID,
            version: Version::parse("1.0.0").expect("a version"),
        },
    })
}

/// The description of the function `id` of `module`, named `name`, whose
/// `parameters` (id, name, whether mutable) take any value, as its return
/// does.
pub fn describe(
    module: Module,
    id: Uuid,
    name: &str,
    parameters: Vec<(Uuid, String, bool)>,
) -> ModuleFunction {
    ModuleFunction {
        module_id: module.id,
        function_id: id,
        function_name: name.to_string(),
        function: Function {
            parameter_ordering: parameters.iter().map(|(id, ..)| *id).collect(),
            parameters: parameters
                .into_iter()
                .map(|(id, name, mutable)| {
                    (
                        id,
                        // Not optional: an argument passes as it is, and an
                        // absent one is no argument.
                        Parameter {
                            name,
                            ty: dynamic(),
                            mutable,
                        },
                    )
                })
                .collect(),
            return_ty: dynamic(),
        },
    }
}

/// The description of `kind`'s function.
pub fn describe_kind(kind: &Kind) -> ModuleFunction {
    // The node first: a call names its site before anything else.
    let mut parameters: Vec<(Uuid, String, bool)> = vec![(node_param(), "node".into(), false)];
    parameters.extend(
        declared_inputs(kind)
            .into_iter()
            .map(|port| (input_param(&port), port, false)),
    );
    parameters.extend(
        FIELDS
            .iter()
            .map(|(field, _)| (param_field(field), format!("param.{field}"), false)),
    );
    parameters.push((time_param(), "t".into(), false));
    parameters.push((dt_param(), "dt".into(), false));
    parameters.push((state_param(), "state".into(), true));
    parameters.push((ports_param(), "ports".into(), false));
    describe(
        module_of(kind),
        function_id(kind),
        &kind_name(kind),
        parameters,
    )
}

/// The three modules' functions: one per node kind, [`SELECT`] and
/// [`EXTERNAL`].
pub fn function_index() -> &'static FunctionIndex {
    static INDEX: OnceLock<FunctionIndex> = OnceLock::new();
    INDEX.get_or_init(|| {
        let mut index: FunctionIndex = KINDS
            .iter()
            .map(|kind| (function_id(kind), describe_kind(kind)))
            .collect();
        index.insert(
            select_function(),
            describe(
                DATAFLOW,
                select_function(),
                SELECT,
                vec![
                    (input_param("in"), "in".into(), false),
                    (selector_param(), "selector".into(), false),
                    (node_param(), "node".into(), false),
                ],
            ),
        );
        index.insert(
            external_function(),
            describe_kind_as(&Kind::ExternalFunction, EXTERNAL),
        );
        index
    })
}

fn describe_kind_as(kind: &Kind, name: &str) -> ModuleFunction {
    let mut described = describe_kind(kind);
    described.function_id = external_function();
    described.function_name = name.to_string();
    described
}

// Node parameters as values.
//====================================================================

/// The parameters of `params` that differ from their default, each as its
/// parameter id and its value: the literal arguments of a node's call.
pub fn encode(params: &Params) -> Result<Vec<(Uuid, Value)>, String> {
    let mut encoded = Vec::new();
    let mut push = |field: &str, value: Value| encoded.push((param_field(field), value));
    let floats = |values: &Vec<f32>| Value::ArrayF32(values.clone());
    let strings = |values: &Vec<String>| Value::ArrayString(values.clone());
    if let Some(value) = &params.value {
        push("value", value.clone());
    }
    for (field, number) in [("min", params.min), ("max", params.max)] {
        if number != 0.0 {
            push(field, Value::F32(number));
        }
    }
    for (field, number) in [
        ("frequency", params.frequency),
        ("phase", params.phase),
        ("x", params.x),
        ("y", params.y),
        ("z", params.z),
        ("in_min", params.in_min),
        ("in_max", params.in_max),
        ("out_min", params.out_min),
        ("out_max", params.out_max),
        ("in_low", params.in_low),
        ("in_anchor", params.in_anchor),
        ("in_high", params.in_high),
        ("out_low", params.out_low),
        ("out_anchor", params.out_anchor),
        ("out_high", params.out_high),
        ("bone1", params.bone1),
        ("bone2", params.bone2),
        ("bone3", params.bone3),
        ("tol_pos", params.tol_pos),
        ("tol_rot", params.tol_rot),
        ("index", params.index),
        ("noise_seed", params.noise_seed),
        ("octaves", params.octaves),
        ("lacunarity", params.lacunarity),
        ("persistence", params.persistence),
        ("stiffness", params.stiffness),
        ("damping", params.damping),
        ("mass", params.mass),
        ("half_life", params.half_life),
        ("max_rate", params.max_rate),
    ] {
        if let Some(number) = number {
            push(field, Value::F32(number));
        }
    }
    if let Some(mode) = &params.round_mode {
        let name = serde_json::to_value(mode).map_err(|e| e.to_string())?;
        push(
            "round_mode",
            Value::String(name.as_str().unwrap_or_default().to_string()),
        );
    }
    for (field, flag) in [
        ("clamp", params.clamp),
        ("spawn_on_load", params.spawn_on_load),
    ] {
        if let Some(flag) = flag {
            push(field, Value::Boolean(flag));
        }
    }
    for (field, text) in [
        ("urdf_xml", &params.urdf_xml),
        ("root_link", &params.root_link),
        ("tip_link", &params.tip_link),
        ("keys", &params.keys),
    ] {
        if let Some(text) = text {
            push(field, Value::String(text.clone()));
        }
    }
    for (field, values) in [
        ("seed", &params.seed),
        ("weights", &params.weights),
        ("sizes", &params.sizes),
    ] {
        if let Some(values) = values {
            push(field, floats(values));
        }
    }
    if let Some(max_iters) = params.max_iters {
        push("max_iters", Value::U32(max_iters));
    }
    if let Some(joint_defaults) = &params.joint_defaults {
        let json = serde_json::to_string(joint_defaults).map_err(|e| e.to_string())?;
        push("joint_defaults", Value::String(json));
    }
    for (field, values) in [
        ("case_labels", &params.case_labels),
        ("record_keys", &params.record_keys),
    ] {
        if let Some(values) = values {
            push(field, strings(values));
        }
    }
    for (field, id) in [("function", params.function), ("module", params.module)] {
        if let Some(id) = id {
            push(field, Value::String(id.to_string()));
        }
    }
    if let Some(ids) = &params.param_ids {
        push(
            "param_ids",
            Value::ArrayString(ids.iter().map(Uuid::to_string).collect()),
        );
    }
    Ok(encoded)
}

fn as_f32(value: &Value) -> Option<f32> {
    match value {
        Value::F32(v) => Some(*v),
        Value::F64(v) => Some(*v as f32),
        Value::I32(v) => Some(*v as f32),
        Value::I64(v) => Some(*v as f32),
        Value::U32(v) => Some(*v as f32),
        Value::U64(v) => Some(*v as f32),
        _ => None,
    }
}

fn as_string(value: &Value) -> Option<&str> {
    match value {
        Value::String(text) => Some(text),
        _ => None,
    }
}

fn as_strings(value: &Value) -> Option<Vec<String>> {
    match value {
        Value::ArrayString(items) => Some(items.clone()),
        Value::ArrayValue(items) => items
            .iter()
            .map(|item| as_string(item).map(str::to_string))
            .collect(),
        _ => None,
    }
}

fn as_floats(value: &Value) -> Option<Vec<f32>> {
    match value {
        Value::ArrayF32(items) => Some(items.clone()),
        Value::ArrayF64(items) => Some(items.iter().map(|v| *v as f32).collect()),
        Value::ArrayValue(items) => items.iter().map(as_f32).collect(),
        _ => None,
    }
}

fn parse_uuid(text: &str) -> Result<Uuid, String> {
    Uuid::parse_str(text).map_err(|e| format!("'{text}' is not a uuid: {e}"))
}

/// Set the field at `at` of `params` from its value.
fn set_field(params: &mut Params, at: usize, value: Value) -> Result<(), String> {
    let (field, kind) = FIELDS[at];
    let wrong = || format!("param.{field} does not take {value:?}");
    let f32_of = || as_f32(&value).ok_or_else(wrong);
    let string_of = || as_string(&value).map(str::to_string).ok_or_else(wrong);
    match (field, kind) {
        ("value", _) => params.value = Some(value.clone()),
        ("min", _) => params.min = f32_of()?,
        ("max", _) => params.max = f32_of()?,
        ("max_iters", _) => params.max_iters = Some(f32_of()? as u32),
        ("clamp", _) => {
            params.clamp = Some(match value {
                Value::Boolean(on) => on,
                _ => return Err(wrong()),
            })
        }
        ("spawn_on_load", _) => {
            params.spawn_on_load = Some(match value {
                Value::Boolean(on) => on,
                _ => return Err(wrong()),
            })
        }
        ("round_mode", _) => {
            params.round_mode = Some(
                serde_json::from_value(serde_json::Value::String(string_of()?))
                    .map_err(|e| e.to_string())?,
            )
        }
        ("joint_defaults", _) => {
            params.joint_defaults =
                Some(serde_json::from_str(&string_of()?).map_err(|e| e.to_string())?)
        }
        ("urdf_xml", _) => params.urdf_xml = Some(string_of()?),
        ("root_link", _) => params.root_link = Some(string_of()?),
        ("tip_link", _) => params.tip_link = Some(string_of()?),
        ("keys", _) => params.keys = Some(string_of()?),
        ("seed", _) => params.seed = Some(as_floats(&value).ok_or_else(wrong)?),
        ("weights", _) => params.weights = Some(as_floats(&value).ok_or_else(wrong)?),
        ("sizes", _) => params.sizes = Some(as_floats(&value).ok_or_else(wrong)?),
        ("case_labels", _) => params.case_labels = Some(as_strings(&value).ok_or_else(wrong)?),
        ("record_keys", _) => params.record_keys = Some(as_strings(&value).ok_or_else(wrong)?),
        ("function", _) => params.function = Some(parse_uuid(&string_of()?)?),
        ("module", _) => params.module = Some(parse_uuid(&string_of()?)?),
        ("param_ids", _) => {
            params.param_ids = Some(
                as_strings(&value)
                    .ok_or_else(wrong)?
                    .iter()
                    .map(|id| parse_uuid(id))
                    .collect::<Result<_, _>>()?,
            )
        }
        (field, FieldKind::OptF32) => {
            let number = Some(f32_of()?);
            match field {
                "frequency" => params.frequency = number,
                "phase" => params.phase = number,
                "x" => params.x = number,
                "y" => params.y = number,
                "z" => params.z = number,
                "in_min" => params.in_min = number,
                "in_max" => params.in_max = number,
                "out_min" => params.out_min = number,
                "out_max" => params.out_max = number,
                "in_low" => params.in_low = number,
                "in_anchor" => params.in_anchor = number,
                "in_high" => params.in_high = number,
                "out_low" => params.out_low = number,
                "out_anchor" => params.out_anchor = number,
                "out_high" => params.out_high = number,
                "bone1" => params.bone1 = number,
                "bone2" => params.bone2 = number,
                "bone3" => params.bone3 = number,
                "tol_pos" => params.tol_pos = number,
                "tol_rot" => params.tol_rot = number,
                "index" => params.index = number,
                "noise_seed" => params.noise_seed = number,
                "octaves" => params.octaves = number,
                "lacunarity" => params.lacunarity = number,
                "persistence" => params.persistence = number,
                "stiffness" => params.stiffness = number,
                "damping" => params.damping = number,
                "mass" => params.mass = number,
                "half_life" => params.half_life = number,
                "max_rate" => params.max_rate = number,
                other => return Err(format!("param.{other} is not a number field")),
            }
        }
        (other, _) => return Err(format!("param.{other} has no decoding")),
    }
    Ok(())
}

/// A selector as the value of [`SELECT`]'s `selector` argument.
pub fn encode_selector(selector: &Selector) -> Value {
    Value::ArrayValue(
        selector
            .iter()
            .map(|segment| match segment {
                SelectorSegment::Field(field) => Value::String(field.clone()),
                SelectorSegment::Index(index) => Value::U64(*index as u64),
            })
            .collect(),
    )
}

fn decode_selector(value: &Value) -> Result<Selector, String> {
    let Value::ArrayValue(segments) = value else {
        return Err(format!("a selector is an array of segments, not {value:?}"));
    };
    segments
        .iter()
        .map(|segment| match segment {
            Value::String(field) => Ok(SelectorSegment::Field(field.clone())),
            Value::U64(index) => Ok(SelectorSegment::Index(*index as usize)),
            other => Err(format!(
                "a selector segment is a field or an index, not {other:?}"
            )),
        })
        .collect()
}

/// Seconds from a clock argument: a float in seconds, an unsigned integer in
/// nanoseconds.
fn seconds(value: &Value) -> f32 {
    match value {
        Value::U64(nanos) => (*nanos as f64 / 1e9) as f32,
        Value::U32(nanos) => (*nanos as f64 / 1e9) as f32,
        Value::I64(nanos) => (*nanos as f64 / 1e9) as f32,
        Value::F32(seconds) => *seconds,
        Value::F64(seconds) => *seconds as f32,
        _ => 0.0,
    }
}

/// The value an argument carries: an optional's content, `None` for an
/// absent one or `()`.
/// `value` as an argument passes it: `None` for no value.
fn present_ref(value: &Value) -> Option<&Value> {
    match value {
        Value::Option(Some(value)) => present_ref(value),
        Value::Option(None) | Value::Unit => None,
        value => Some(value),
    }
}

fn present(value: Value) -> Option<Value> {
    match value {
        Value::Option(Some(value)) => present(*value),
        Value::Option(None) | Value::Unit => None,
        value => Some(value),
    }
}

// State as values.
//====================================================================

fn some(value: Option<Value>) -> Value {
    Value::Option(value.map(Box::new))
}

/// A node's runtime state as the value of its `state` parameter: the
/// smoothing nodes' buffers as values of their input's shape, an IK node's
/// joints and last solve, a task run's latched status and outputs, a spawn's
/// last arguments.
fn encode_state(state: NodeRuntimeState) -> Value {
    match state {
        NodeRuntimeState::Spring(state) => Value::ArrayValue(vec![
            state.layout.reconstruct(&state.position),
            state.layout.reconstruct(&state.velocity),
            state.layout.reconstruct(&state.target),
        ]),
        NodeRuntimeState::Damp(state) => state.layout.reconstruct(&state.value),
        NodeRuntimeState::Slew(state) => state.layout.reconstruct(&state.value),
        #[cfg(feature = "urdf_ik")]
        NodeRuntimeState::UrdfKinematics(state) => crate::eval::urdfik::encode_state(&state),
        NodeRuntimeState::TaskRun(state) => {
            Value::ArrayValue(vec![some(state.latched), some(state.outputs)])
        }
        NodeRuntimeState::Spawn(state) => Value::ArrayValue(vec![
            Value::Structure(Structure {
                id: outputs_structure(),
                fields: state
                    .args
                    .into_iter()
                    .map(|(id, value)| StructureField {
                        id,
                        value: Box::new(value),
                    })
                    .collect(),
            }),
            some(state.when),
        ]),
    }
}

/// The runtime state `value` encodes for a node of `kind`, `None` for one it
/// does not encode (a node's first call).
fn decode_state(kind: &Kind, value: Value) -> Option<NodeRuntimeState> {
    let flat = |value: &Value| flatten_numeric(value);
    match (kind, value) {
        (Kind::Spring, Value::ArrayValue(parts)) if parts.len() == 3 => {
            let (position, velocity, target) =
                (flat(&parts[0])?, flat(&parts[1])?, flat(&parts[2])?);
            Some(NodeRuntimeState::Spring(SpringState {
                layout: position.layout,
                position: position.data,
                velocity: velocity.data,
                target: target.data,
            }))
        }
        (Kind::Damp, value) => {
            let value = flat(&value)?;
            Some(NodeRuntimeState::Damp(DampState {
                layout: value.layout,
                value: value.data,
            }))
        }
        (Kind::Slew, value) => {
            let value = flat(&value)?;
            Some(NodeRuntimeState::Slew(SlewState {
                layout: value.layout,
                value: value.data,
            }))
        }
        (Kind::TaskRun, Value::ArrayValue(parts)) if parts.len() == 2 => {
            let mut parts = parts.into_iter();
            Some(NodeRuntimeState::TaskRun(TaskRunState {
                latched: parts.next().and_then(present),
                outputs: parts.next().and_then(present),
            }))
        }
        (Kind::Spawn, Value::ArrayValue(parts)) if parts.len() == 2 => {
            let mut parts = parts.into_iter();
            let args = match parts.next()? {
                Value::Structure(args) => args
                    .fields
                    .into_iter()
                    .map(|field| (field.id, *field.value))
                    .collect(),
                _ => return None,
            };
            Some(NodeRuntimeState::Spawn(SpawnState {
                args,
                when: parts.next().and_then(present),
            }))
        }
        _ => None,
    }
}

// The module.
//====================================================================

/// The functions of the three modules, run in-process, and what they keep
/// between calls that is no node's state: each URDF chain built, by its
/// configuration, and the runs `spawn` nodes requested.
#[derive(Default)]
pub struct DataflowNodes {
    /// The module each external function belongs to, for `external` and
    /// `taskrun` calls naming no module.
    function_modules: HashMap<Uuid, Uuid>,
    /// The module of a function `function_modules` does not route.
    default_module: Option<Uuid>,
    /// The URDF chains built, by the hash of their configuration.
    #[cfg(feature = "urdf_ik")]
    chains: crate::eval::urdfik::Chains,
    /// The runs `spawn` nodes requested since they were last taken.
    spawns: Vec<SpawnRequest>,
    /// The input layouts built, by function and the ports a call passes.
    layouts: HashMap<(Uuid, PortSet), std::rc::Rc<PortLayout>>,
    /// The output layouts built, by function and output ports: `None` for a
    /// node whose one port is `out`.
    output_layouts: HashMap<(Uuid, Option<Vec<String>>), std::rc::Rc<OutputLayout>>,
    /// The callables registered through a [`Bridge`], by id: a tree's node
    /// ticks, which call back through the bridge that runs them.
    callables: HashMap<u64, std::rc::Rc<dyn Callable>>,
    /// The id the next callable registered gets. Ids start at
    /// [`CALLABLE_IDS`], apart from the wrapped bridge's own.
    next_callable: u64,
    /// The call sites, by graph node id: what each one's static arguments
    /// decode to. Boxed, as a site is large and the map grows with the
    /// graph.
    sites: HashMap<String, Box<Site>>,
    /// The call sites of calls naming no graph node (a behaviour tree's expressions), by function: each function's
    /// own, so calls of different functions do not decode their statics again (nao-rl perf 2026-12-09: one shared
    /// site was prepared again on every call)
    anonymous_sites: HashMap<(Uuid, usize), Box<Site>>,
    /// The runtime a call evaluates its node in, kept between calls.
    scratch: Context,
    /// The buffer a call collects its inputs in, kept between calls.
    inputs: Vec<(usize, Value)>,
}

/// An output layout, and the field id of each of its ports in the structure
/// a multi-port node returns.
type OutputLayout = (PortLayout, Vec<Uuid>);

/// Where the ids of the callables a [`Bridge`] registers start.
const CALLABLE_IDS: u64 = 1 << 62;

impl DataflowNodes {
    /// A module with no function routed to another module.
    pub fn new() -> Self {
        Self::default()
    }

    /// Route each function of `function_modules` to its module, for the
    /// `external` and `taskrun` calls that name no module.
    pub fn set_function_modules(
        &mut self,
        function_modules: std::collections::HashMap<Uuid, Uuid>,
    ) {
        self.function_modules = function_modules.into_iter().collect();
    }

    /// Route every function `function_modules` does not to `module`.
    pub fn set_default_module(&mut self, module: Option<Uuid>) {
        self.default_module = module;
    }

    /// The runs the `spawn` nodes requested since this was last asked, in
    /// the order they requested them.
    pub fn take_spawns(&mut self) -> Vec<SpawnRequest> {
        std::mem::take(&mut self.spawns)
    }

    /// Forget what the module keeps for each node `keep` refuses, such as
    /// the nodes a load removed. A node is named by the `node` argument its
    /// calls pass.
    pub fn retain_sites(&mut self, keep: impl Fn(&str) -> bool) {
        self.sites.retain(|node, _| keep(node));
    }

    /// The number of nodes the module keeps something for.
    pub fn sites(&self) -> usize {
        self.sites.len()
    }

    /// The runtime state the `state` argument `value` holds for a node of
    /// `kind` with the parameters `params`: what its next call starts from.
    /// `None` before its first call.
    pub fn state(
        &self,
        kind: &Kind,
        params: &Params,
        value: Option<&Value>,
    ) -> Option<NodeRuntimeState> {
        // No state before the first call, whatever the module keeps for
        // other nodes of the same configuration.
        let value = value?;
        #[cfg(feature = "urdf_ik")]
        if matches!(kind, Kind::UrdfIkPosition | Kind::UrdfIkPose | Kind::UrdfFk) {
            return crate::eval::urdfik::prepared_state(&self.chains, params, Some(value))
                .map(NodeRuntimeState::UrdfKinematics);
        }
        #[cfg(not(feature = "urdf_ik"))]
        let _ = params;
        decode_state(kind, value.clone())
    }

    /// A bridge answering this module's calls and passing every other to
    /// `inner`.
    pub fn bridge<'a>(&'a mut self, inner: &'a mut dyn CallBridge) -> Bridge<'a> {
        Bridge {
            module: self,
            inner,
        }
    }

    /// Answer `call`, a call to one of this module's functions; `inner` runs
    /// the calls a function makes to other modules.
    pub fn call(
        &mut self,
        call: Call,
        inner: &mut dyn CallBridge,
    ) -> Result<CallResult, CallError> {
        // owned: the inputs are moved into the call site, not copied (perf)
        let mut args: Vec<(Uuid, std::borrow::Cow<'_, Value>)> = call
            .args
            .into_iter()
            .map(|field| (field.id, std::borrow::Cow::Owned(*field.value)))
            .collect();
        self.evaluate(call.id, &mut args, inner)
            .map_err(|message| CallError::Generic { message })
    }

    /// Answer a call of `function`, one of this module's functions, with
    /// `args` borrowed: a call copies only the values it keeps.
    pub fn call_borrowed(
        &mut self,
        function: Uuid,
        args: &[(Uuid, &Value)],
        inner: &mut dyn CallBridge,
    ) -> Result<CallResult, CallError> {
        let mut args: Vec<(Uuid, std::borrow::Cow<'_, Value>)> = args
            .iter()
            .map(|(id, value)| (*id, std::borrow::Cow::Borrowed(*value)))
            .collect();
        self.evaluate(function, &mut args, inner)
            .map_err(|message| CallError::Generic { message })
    }

    /// A call of `function` on `args`: an input is moved out of its argument when the argument is owned, copied when
    /// it is borrowed.
    fn evaluate(
        &mut self,
        function: Uuid,
        args: &mut [(Uuid, std::borrow::Cow<'_, Value>)],
        inner: &mut dyn CallBridge,
    ) -> Result<CallResult, String> {
        let kind = if function == external_function() {
            Kind::ExternalFunction
        } else if function == select_function() {
            let view: Vec<(Uuid, &Value)> =
                args.iter().map(|(id, value)| (*id, &**value)).collect();
            return select(&view);
        } else {
            kind_of(function)
                .cloned()
                .ok_or_else(|| format!("no node kind has the function {function}"))?
        };
        let roles = roles();
        let ports_table = input_ports();
        // The call site: the graph node, named by the first argument. Its
        // static arguments (the node's parameters, ports and declared
        // shapes) are decoded once, and again only when one changes.
        let node_owned: Option<String>;
        let node: &str = match args.first().map(|(id, value)| (roles.get(id), value)) {
            Some((Some(Role::Node), value)) => {
                node_owned = present_ref(value).and_then(as_string).map(str::to_string);
                node_owned.as_deref().unwrap_or_default()
            }
            _ => "",
        };
        // a tree's scalar arithmetic, logic and comparisons: answered at once, without the call site's layouts
        if node.is_empty() {
            if let Some(ret) =
                fast::scalar(&kind, args.iter().map(|(id, value)| (*id, &**value)), roles)
            {
                return Ok(CallResult {
                    ret,
                    mutated: Vec::new(),
                });
            }
        }
        let site = if node.is_empty() {
            // by function and number of arguments: calls of one function with different ports (an `add` of two
            // operands, one of three) keep their own input layouts
            self.anonymous_sites
                .entry((function, args.len()))
                .or_insert_with(|| Box::new(Site::new(node)))
        } else {
            match self.sites.get_mut(node) {
                Some(site) => site,
                None => self
                    .sites
                    .entry(node.to_string())
                    .or_insert_with(|| Box::new(Site::new(node))),
            }
        };
        let mut inputs = std::mem::take(&mut self.inputs);
        inputs.clear();
        let mut state = None;
        let (mut t, mut dt) = (0.0, 0.0);
        let mut statics = 0;
        let mut changed = site.function != function;
        let mut port_set: PortSet = [0; PORT_SET_BITS / 64];
        for (id, argument) in args.iter_mut() {
            let id = *id;
            let value: &Value = argument;
            let Some(role) = roles.get(&id) else {
                return Err(format!("{} has no parameter {id}", kind_name(&kind)));
            };
            match role {
                Role::Field(_) | Role::Ports => {
                    let same = site
                        .statics
                        .get(statics)
                        .is_some_and(|(known, stated)| *known == id && **stated == *value);
                    if !same {
                        changed = true;
                        site.statics.truncate(statics);
                        site.statics.push((id, Box::new(value.clone())));
                    }
                    statics += 1;
                    continue;
                }
                Role::Node | Role::Selector => continue,
                _ => {}
            }
            if present_ref(value).is_none() {
                continue;
            }
            match role {
                Role::Input(at) => {
                    port_set[at / 64] |= 1 << (at % 64);
                    let taken = std::mem::replace(argument, std::borrow::Cow::Owned(Value::Unit));
                    inputs.push((
                        *at,
                        present(taken.into_owned()).expect("present, checked above"),
                    ));
                }
                Role::State => {
                    let taken = std::mem::replace(argument, std::borrow::Cow::Owned(Value::Unit));
                    state = present(taken.into_owned());
                }
                Role::Time => t = seconds(present_ref(argument).expect("present")),
                Role::Dt => dt = seconds(present_ref(argument).expect("present")),
                _ => {}
            }
        }
        if site.statics.len() != statics {
            changed = true;
            site.statics.truncate(statics);
        }
        if changed {
            site.prepare(function, &kind, node, &mut self.output_layouts)?;
        }

        // The inputs in the layout the plan gives them. A layout is the one
        // of the ports a call passes, which come in signature order: the
        // slot of each input is found once, and the slots are reset only
        // when the ports change.
        if site
            .input_layout
            .as_ref()
            .is_none_or(|(set, _)| *set != port_set)
        {
            let layout = self
                .layouts
                .entry((function, port_set))
                .or_insert_with(|| {
                    std::rc::Rc::new(input_layout(
                        &kind,
                        inputs.iter().map(|(port, _)| ports_table[*port].as_str()),
                    ))
                })
                .clone();
            site.slot_of = inputs
                .iter()
                .map(|(port, _)| layout.slot(&ports_table[*port]))
                .collect();
            site.slots.clear();
            site.slots.resize(layout.slots.len(), Value::F32(0.0));
            site.present.clear();
            site.present.resize(layout.slots.len(), false);
            site.input_layout = Some((port_set, layout));
        }
        let Some((_, layout)) = &site.input_layout else {
            unreachable!("the input layout is set above");
        };
        let layout = layout.clone();
        for ((_, value), slot) in inputs.drain(..).zip(&site.slot_of) {
            if let Some(slot) = *slot {
                site.slots[slot] = value;
                site.present[slot] = true;
            }
        }
        self.inputs = inputs;
        let inputs = eval_node::InputSlots::new(&site.slots, &site.present, &layout);

        let rt = &mut self.scratch;
        rt.t = t;
        rt.dt = dt;
        rt.state = None;
        rt.spawns.clear();
        let node = eval_node::Node {
            id: &site.id,
            kind: &site.kind,
            params: &site.params,
        };
        #[cfg(feature = "urdf_ik")]
        if matches!(kind, Kind::UrdfIkPosition | Kind::UrdfIkPose | Kind::UrdfFk) {
            if let Some(prepared) =
                crate::eval::urdfik::prepared_state(&self.chains, node.params, state.as_ref())
            {
                rt.state = Some(NodeRuntimeState::UrdfKinematics(prepared));
            }
            state = None;
        }
        if let Some(state) = state.and_then(|state| decode_state(&kind, state)) {
            rt.state = Some(state);
        }
        let output_layout = site
            .output_layout
            .clone()
            .ok_or_else(|| format!("{}: no output layout", site.id))?;
        let mut out = std::mem::take(&mut site.out);
        out.clear();
        {
            let mut outputs = eval_node::OutputSlots::new(&mut out, &output_layout.0);
            let mut host = ModuleFunctions {
                bridge: inner,
                function_modules: &self.function_modules,
                default_module: self.default_module,
            };
            eval_node::eval_node_inner(rt, &node, &inputs, &mut outputs, Some(&mut host))?;
        }
        site.out = out;
        self.spawns.append(&mut rt.spawns);
        #[cfg(feature = "urdf_ik")]
        if let Some(NodeRuntimeState::UrdfKinematics(state)) = &rt.state {
            crate::eval::urdfik::keep_chain(&mut self.chains, state);
        }

        let ret = if site.ports.is_none() {
            site.out.drain(..).next().unwrap_or(Value::Unit)
        } else {
            let mut values = site.out.drain(..);
            Value::Structure(Structure {
                id: outputs_structure(),
                fields: output_layout
                    .1
                    .iter()
                    .map(|field| StructureField {
                        id: *field,
                        value: Box::new(values.next().unwrap_or(Value::Unit)),
                    })
                    .collect(),
            })
        };
        let mutated = if is_stateful(&kind) {
            rt.state
                .take()
                .map(|state| {
                    vec![StructureField {
                        id: state_param(),
                        value: Box::new(encode_state(state)),
                    }]
                })
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        Ok(CallResult { ret, mutated })
    }
}

/// A call site of the module: one graph node, what its static arguments
/// decode to, and the buffers its calls reuse.
struct Site {
    /// The function its calls name.
    function: Uuid,
    /// Its static arguments (parameters, ports), in the order its calls pass
    /// them.
    statics: Vec<(Uuid, Box<Value>)>,
    /// The graph node: its id, which names it in errors and keys its
    /// state.
    id: String,
    /// The kind of node its calls evaluate.
    kind: Kind,
    /// The node's parameters, decoded from its static arguments.
    params: Params,
    /// Its output ports, for a node with ports beyond `out`.
    ports: Option<Vec<String>>,
    output_layout: Option<std::rc::Rc<OutputLayout>>,
    /// The input layout of the ports its last call passed.
    input_layout: Option<(PortSet, std::rc::Rc<PortLayout>)>,
    /// The slot of each input its calls pass, in the order they pass them.
    slot_of: Vec<Option<usize>>,
    slots: Vec<Value>,
    present: Vec<bool>,
    out: Vec<Value>,
}

impl Site {
    fn new(node: &str) -> Self {
        Self {
            function: Uuid::nil(),
            statics: Vec::new(),
            id: node.to_string(),
            kind: Kind::Constant,
            params: Params::default(),
            ports: None,
            output_layout: None,
            input_layout: None,
            slot_of: Vec::new(),
            slots: Vec::new(),
            present: Vec::new(),
            out: Vec::new(),
        }
    }

    /// Decode the site's static arguments into its node, for calls of
    /// `function`, a node of `kind`.
    fn prepare(
        &mut self,
        function: Uuid,
        kind: &Kind,
        node: &str,
        output_layouts: &mut HashMap<(Uuid, Option<Vec<String>>), std::rc::Rc<OutputLayout>>,
    ) -> Result<(), String> {
        let roles = roles();
        let mut params = Params::default();
        let mut ports = None;
        for (id, value) in &self.statics {
            let Some(value) = present((**value).clone()) else {
                continue;
            };
            match roles.get(id) {
                Some(Role::Field(at)) => set_field(&mut params, *at, value)?,
                Some(Role::Ports) => ports = as_strings(&value),
                _ => {}
            }
        }
        self.id = node.to_string();
        self.kind = kind.clone();
        self.params = params;
        self.output_layout = Some(
            output_layouts
                .entry((function, ports.clone()))
                .or_insert_with(|| {
                    let ports = ports.clone().unwrap_or_else(|| vec!["out".to_string()]);
                    let variadics = output_variadics(kind, &ports);
                    let fields = ports.iter().map(|port| output_field(port)).collect();
                    std::rc::Rc::new((layout_of(ports, variadics), fields))
                })
                .clone(),
        );
        self.ports = ports;
        self.function = function;
        self.input_layout = None;
        Ok(())
    }
}

/// A tree's calls of `function` with arguments for `parameters`, in that
/// order, resolved once: [`ScalarPlan::eval`] answers such a call's values
/// as the call does, to the bit, or says it does not. `None` when no such
/// call is answered in place (a node kind other than the scalar ones the
/// fast path serves, or a parameter that is no input port). What a compiled
/// tree computes in place of calling.
pub fn scalar_plan(function: Uuid, parameters: &[Uuid]) -> Option<ScalarPlan> {
    fast::ScalarPlan::new(kind_of(function)?, parameters, roles())
}

pub use fast::ScalarPlan;

/// A [`ScalarPlan`] of the shape the parameters pack, answering `values`:
/// what code generated ahead of time calls for a plan
/// ([`ScalarPlan::rust`]). One function per shape, its plan a constant.
#[doc(hidden)]
#[inline(never)]
pub fn eval_const<
    const KIND: u8,
    const PORTS: u128,
    const ORDER: u64,
    const ARGUMENTS: u8,
    const OPERANDS: u8,
>(
    values: &[Option<&Value>],
) -> Option<Value> {
    const { ScalarPlan::from_packed(KIND, PORTS, ORDER, ARGUMENTS, OPERANDS) }.eval(values)
}

/// The scalar nodes of a behaviour tree's expressions (nao-rl perf 2026-12-09: a tree's expression is a call per
/// node, and the call site's layouts cost ten times its arithmetic). Each answer is the general evaluation's for the
/// same arguments, to the bit: the same `f32` operations in the same order, on the same conversions
/// (`numeric::as_float`, `numeric::as_bool`, a scalar number read as `value_layout`'s `number` reads it). Anything
/// else (a vector operand, a static parameter, state, time, an absent input) takes the general path.
mod fast {
    use super::{input_ports, present_ref, Kind, Role};
    use crate::eval::numeric::{as_bool, as_float};
    use crate::eval::variadic::parse_variadic_key;
    use arora_types::value::Value;
    use std::sync::OnceLock;
    use uuid::Uuid;

    #[derive(Clone, Copy, PartialEq, Debug)]
    enum Port {
        Operand(usize),
        Lhs,
        Rhs,
        In,
        Cond,
        Then,
        Else,
        V,
        Index,
        Other,
    }

    fn ports() -> &'static [Port] {
        static PORTS: OnceLock<Vec<Port>> = OnceLock::new();
        PORTS.get_or_init(|| {
            input_ports()
                .iter()
                .map(|name| match name.as_str() {
                    "lhs" => Port::Lhs,
                    "rhs" => Port::Rhs,
                    "in" => Port::In,
                    "cond" => Port::Cond,
                    "then" => Port::Then,
                    "else" => Port::Else,
                    "v" => Port::V,
                    "index" => Port::Index,
                    name => match parse_variadic_key(name) {
                        ("operand", Some(i)) => Port::Operand(i),
                        _ => Port::Other,
                    },
                })
                .collect()
        })
    }

    /// A named port's place among the named ports.
    fn slot(port: Port) -> usize {
        match port {
            Port::Lhs => 0,
            Port::Rhs => 1,
            Port::In => 2,
            Port::Cond => 3,
            Port::Then => 4,
            Port::Else => 5,
            Port::V => 6,
            Port::Index => 7,
            Port::Operand(_) | Port::Other => 8,
        }
    }

    /// A scalar number, as `value_layout::number` reads one.
    fn number(value: &Value) -> Option<f32> {
        Some(match value {
            Value::F32(x) => *x,
            Value::F64(x) => *x as f32,
            Value::U8(x) => *x as f32,
            Value::U16(x) => *x as f32,
            Value::U32(x) => *x as f32,
            Value::U64(x) => *x as f32,
            Value::I8(x) => *x as f32,
            Value::I16(x) => *x as f32,
            Value::I32(x) => *x as f32,
            Value::I64(x) => *x as f32,
            _ => return None,
        })
    }

    /// The node kinds [`scalar`] answers (for some arguments).
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    #[repr(u8)]
    enum ScalarKind {
        Add,
        Multiply,
        Subtract,
        Divide,
        Min,
        Max,
        Abs,
        Sqrt,
        And,
        Or,
        Not,
        GreaterThan,
        LessThan,
        If,
        VectorIndex,
    }

    const SCALAR_KINDS: [ScalarKind; 15] = [
        ScalarKind::Add,
        ScalarKind::Multiply,
        ScalarKind::Subtract,
        ScalarKind::Divide,
        ScalarKind::Min,
        ScalarKind::Max,
        ScalarKind::Abs,
        ScalarKind::Sqrt,
        ScalarKind::And,
        ScalarKind::Or,
        ScalarKind::Not,
        ScalarKind::GreaterThan,
        ScalarKind::LessThan,
        ScalarKind::If,
        ScalarKind::VectorIndex,
    ];

    /// The scalar kind `kind` is, if [`scalar`] answers it.
    fn scalar_kind(kind: &Kind) -> Option<ScalarKind> {
        Some(match kind {
            Kind::Add => ScalarKind::Add,
            Kind::Multiply => ScalarKind::Multiply,
            Kind::Subtract => ScalarKind::Subtract,
            Kind::Divide => ScalarKind::Divide,
            Kind::Min => ScalarKind::Min,
            Kind::Max => ScalarKind::Max,
            Kind::Abs => ScalarKind::Abs,
            Kind::Sqrt => ScalarKind::Sqrt,
            Kind::And => ScalarKind::And,
            Kind::Or => ScalarKind::Or,
            Kind::Not => ScalarKind::Not,
            Kind::GreaterThan => ScalarKind::GreaterThan,
            Kind::LessThan => ScalarKind::LessThan,
            Kind::If => ScalarKind::If,
            Kind::VectorIndex => ScalarKind::VectorIndex,
            _ => return None,
        })
    }

    /// A call of a scalar node with given parameters, resolved once: what
    /// [`scalar`] finds of each argument (its port) before reading the
    /// values. [`ScalarPlan::eval`] answers as [`scalar`] does on the same
    /// arguments.
    #[derive(Clone, Copy, Debug)]
    pub struct ScalarPlan {
        kind: ScalarKind,
        /// By argument: its port, the first `arguments` of them.
        ports: [Port; 9],
        arguments: u8,
        /// The operands' argument positions, in operand order (as `scalar`
        /// sorts them), the first `operands` of them.
        order: [u8; 8],
        operands: u8,
    }

    impl ScalarPlan {
        /// The plan of a call of a node of `kind` with arguments for
        /// `parameters`, in the order they will come; `None` when `scalar`
        /// would refuse them whatever their values.
        pub(super) fn new(
            kind: &Kind,
            parameters: &[Uuid],
            roles: &hashbrown::HashMap<Uuid, Role>,
        ) -> Option<ScalarPlan> {
            let kind = scalar_kind(kind)?;
            if parameters.len() > 9 {
                return None;
            }
            let table = ports();
            let mut ports = Vec::with_capacity(parameters.len());
            let mut operands: Vec<(usize, usize)> = Vec::new();
            for (k, id) in parameters.iter().enumerate() {
                let port = match roles.get(id)? {
                    Role::Input(at) => table[*at],
                    _ => return None,
                };
                match port {
                    Port::Operand(i) => operands.push((i, k)),
                    Port::Other => return None,
                    _ => {}
                }
                ports.push(port);
            }
            if operands.len() > 8 {
                return None;
            }
            // Stable, as `scalar`'s sort of the same pairs.
            operands.sort_by_key(|(i, _)| *i);
            let mut plan = ScalarPlan {
                kind,
                ports: [Port::Other; 9],
                arguments: ports.len() as u8,
                order: [0; 8],
                operands: operands.len() as u8,
            };
            plan.ports[..ports.len()].copy_from_slice(&ports);
            for (n, (_, k)) in operands.into_iter().enumerate() {
                plan.order[n] = k as u8;
            }
            Some(plan)
        }

        /// The plan's parts packed in integers: its kind, its ports (a
        /// byte each: a named port's slot, an operand's index above 0x80),
        /// its operands' order (a byte each), its numbers of arguments and of
        /// operands.
        pub(super) fn packed(&self) -> (u8, u128, u64, u8, u8) {
            let mut ports = 0u128;
            for (k, port) in self.ports.iter().enumerate() {
                let code: u8 = match *port {
                    Port::Operand(i) => 0x80 + i as u8,
                    Port::Other => 0xff,
                    named => slot(named) as u8,
                };
                ports |= u128::from(code) << (8 * k);
            }
            let mut order = 0u64;
            for (k, at) in self.order.iter().enumerate() {
                order |= u64::from(*at) << (8 * k);
            }
            (self.kind as u8, ports, order, self.arguments, self.operands)
        }

        /// The plan [`packed`](Self::packed) gave.
        pub(super) const fn from_packed(
            kind: u8,
            ports: u128,
            order: u64,
            arguments: u8,
            operands: u8,
        ) -> ScalarPlan {
            let mut decoded = [Port::Other; 9];
            let mut unpacked = [0u8; 8];
            let mut k = 0;
            while k < 9 {
                let code = (ports >> (8 * k)) as u8;
                decoded[k] = match code {
                    0 => Port::Lhs,
                    1 => Port::Rhs,
                    2 => Port::In,
                    3 => Port::Cond,
                    4 => Port::Then,
                    5 => Port::Else,
                    6 => Port::V,
                    7 => Port::Index,
                    0x80..=0xfe => Port::Operand((code - 0x80) as usize),
                    _ => Port::Other,
                };
                if k < 8 {
                    unpacked[k] = (order >> (8 * k)) as u8;
                }
                k += 1;
            }
            ScalarPlan {
                kind: SCALAR_KINDS[kind as usize],
                ports: decoded,
                arguments,
                order: unpacked,
                operands,
            }
        }

        /// The plan as code generated ahead of time calls it: a path to
        /// [`eval_const`](super::eval_const) specialized to this plan, which
        /// takes the values and answers as [`eval`](Self::eval). Every call
        /// of one shape shares one specialized function.
        pub fn rust(&self) -> String {
            let (kind, ports, order, arguments, operands) = self.packed();
            format!(
                "::arora_dataflow_nodes::functions::eval_const::<{kind}, 0x{ports:x}, 0x{order:x}, {arguments}, {operands}>"
            )
        }

        /// The answer to `values`, by argument in the plan's order (`None`:
        /// absent), or `None` when the call must answer them, exactly as
        /// `scalar` answers the same arguments.
        #[inline]
        pub fn eval(&self, values: &[Option<&Value>]) -> Option<Value> {
            if values.len() != self.arguments as usize {
                return None;
            }
            let mut named: [Option<&Value>; 9] = [None; 9];
            for (port, value) in self.ports.iter().zip(values) {
                let value = present_ref((*value)?)?;
                if !matches!(port, Port::Operand(_)) {
                    named[slot(*port)] = Some(value);
                }
            }
            let mut operands: [(usize, Option<&Value>); 8] = [(0, None); 8];
            for (n, k) in self.order[..self.operands as usize].iter().enumerate() {
                let k = *k as usize;
                let Port::Operand(i) = self.ports[k] else {
                    return None;
                };
                operands[n] = (i, Some(present_ref(values[k]?)?));
            }
            compute(
                self.kind,
                &operands[..self.operands as usize],
                &named,
                values.len(),
            )
        }
    }

    /// The answer of a scalar node of `kind` to `args`, or `None` for the general path.
    pub(super) fn scalar<'v>(
        kind: &Kind,
        args: impl ExactSizeIterator<Item = (Uuid, &'v Value)>,
        roles: &hashbrown::HashMap<Uuid, Role>,
    ) -> Option<Value> {
        let count = args.len();
        let kind = scalar_kind(kind)?;
        let ports = ports();
        // the operands by index, the named ports
        let mut operands: [(usize, Option<&Value>); 8] = [(0, None); 8];
        let mut n = 0;
        let mut named: [Option<&Value>; 9] = [None; 9];
        for (id, value) in args {
            let at = match roles.get(&id)? {
                Role::Input(at) => *at,
                Role::Node => continue,
                _ => return None,
            };
            let value = present_ref(value)?;
            match ports[at] {
                Port::Operand(i) => {
                    if n == operands.len() {
                        return None;
                    }
                    operands[n] = (i, Some(value));
                    n += 1;
                }
                Port::Other => return None,
                port => named[slot(port)] = Some(value),
            }
        }
        let operands = &mut operands[..n];
        operands.sort_by_key(|(i, _)| *i);
        compute(kind, operands, &named, count)
    }

    /// The answer of a node of `kind` (one [`scalar`] answers) to its operands in index order and its named ports;
    /// `count`: the call's number of arguments.
    #[inline]
    fn compute(
        kind: ScalarKind,
        operands: &[(usize, Option<&Value>)],
        named: &[Option<&Value>; 9],
        count: usize,
    ) -> Option<Value> {
        let get = |port: Port| named[slot(port)];
        let fold = |op: fn(f32, f32) -> f32, empty: f32| -> Option<Value> {
            match operands.len() {
                0 => Some(Value::F32(empty)),
                1 => operands[0].1.cloned(),
                _ => {
                    let mut acc = number(operands[0].1?)?;
                    for &(_, v) in &operands[1..] {
                        acc = op(acc, number(v?)?);
                    }
                    Some(Value::F32(acc))
                }
            }
        };
        let binary = |op: fn(f32, f32) -> f32| -> Option<Value> {
            Some(Value::F32(op(
                number(get(Port::Lhs)?)?,
                number(get(Port::Rhs)?)?,
            )))
        };
        match kind {
            ScalarKind::Add if operands.len() == count => fold(|x, y| x + y, 0.0),
            ScalarKind::Multiply if operands.len() == count => fold(|x, y| x * y, 1.0),
            ScalarKind::Min if operands.len() == count => fold(f32::min, f32::NAN),
            ScalarKind::Max if operands.len() == count => fold(f32::max, f32::NAN),
            ScalarKind::Subtract => binary(|x, y| x - y),
            ScalarKind::Divide => binary(|x, y| {
                if y.abs() <= f32::EPSILON {
                    f32::NAN
                } else {
                    x / y
                }
            }),
            ScalarKind::Abs => Some(Value::F32(number(get(Port::In)?)?.abs())),
            ScalarKind::Sqrt => Some(Value::F32(number(get(Port::In)?)?.sqrt())),
            ScalarKind::And => Some(Value::Boolean(
                as_bool(get(Port::Lhs)?) && as_bool(get(Port::Rhs)?),
            )),
            ScalarKind::Or => Some(Value::Boolean(
                as_bool(get(Port::Lhs)?) || as_bool(get(Port::Rhs)?),
            )),
            ScalarKind::Not => Some(Value::Boolean(!as_bool(get(Port::In)?))),
            ScalarKind::GreaterThan => Some(Value::Boolean(
                as_float(get(Port::Lhs)?) > as_float(get(Port::Rhs)?),
            )),
            ScalarKind::LessThan => Some(Value::Boolean(
                as_float(get(Port::Lhs)?) < as_float(get(Port::Rhs)?),
            )),
            ScalarKind::If => {
                let branch = if as_bool(get(Port::Cond)?) {
                    get(Port::Then)?
                } else {
                    get(Port::Else)?
                };
                Some(branch.clone())
            }
            ScalarKind::VectorIndex => {
                let index = as_float(get(Port::Index)?);
                let data: &[f32] = match get(Port::V)? {
                    Value::ArrayF32(xs) => xs,
                    _ => return None,
                };
                let i = index.floor() as isize;
                Some(Value::F32(if i >= 0 && i < data.len() as isize {
                    data[i as usize]
                } else {
                    f32::NAN
                }))
            }
            // A variadic kind whose arguments are not all operands.
            _ => None,
        }
    }
}

/// The variadic output groups a node of `kind` with the output ports
/// `ports` has, each with its range of slots: where its evaluation writes
/// them.
fn output_variadics(kind: &Kind, ports: &[String]) -> Vec<(String, VariadicRange)> {
    let Some(group) = crate::ports::ports(kind).variadic_outputs else {
        return Vec::new();
    };
    let id = group.id;
    let stem = id.strip_suffix('s').unwrap_or(id);
    let belongs = |port: &str| {
        crate::eval::variadic::parse_variadic_key(port).0 == id
            || (stem != id
                && port
                    .strip_prefix(stem)
                    .is_some_and(|tail| tail.parse::<usize>().is_ok()))
    };
    let Some(start) = ports.iter().position(|port| belongs(port)) else {
        return Vec::new();
    };
    let len = ports[start..]
        .iter()
        .take_while(|port| belongs(port))
        .count();
    let range = VariadicRange { start, len };
    let mut groups = vec![(id.to_string(), range)];
    if stem != id {
        groups.push((stem.to_string(), range));
    }
    groups
}

/// [`SELECT`]: the part of its input its selector names.
fn select(args: &[(Uuid, &Value)]) -> Result<CallResult, String> {
    let mut input = None;
    let mut selector = None;
    let mut node = "";
    for &(id, value) in args {
        let value = present_ref(value);
        if id == in_param() {
            input = value;
        } else if id == selector_param() {
            selector = value;
        } else if id == node_param() {
            node = value.and_then(as_string).unwrap_or_default();
        }
    }
    let selector = match selector {
        Some(selector) => decode_selector(selector)?,
        None => decode_selector(&Value::ArrayValue(Vec::new()))?,
    };
    let zero = crate::vocab::float(0.0);
    let input = input.unwrap_or(&zero);
    let value = crate::select::select(input, &selector)
        .map_err(|error| format!("selector {selector:?} into node '{node}' failed: {error}"))?;
    Ok(CallResult {
        ret: value,
        mutated: Vec::new(),
    })
}

/// The functions of other modules a node calls, through the bridge: what
/// `externalfunction` and `taskrun` nodes call. A call naming no module goes
/// to the module its function is routed to.
struct ModuleFunctions<'a> {
    bridge: &'a mut dyn CallBridge,
    function_modules: &'a HashMap<Uuid, Uuid>,
    default_module: Option<Uuid>,
}

impl ModuleFunctions<'_> {
    fn module(&self, module: Option<Uuid>, function: Uuid) -> Result<Uuid, String> {
        module
            .or_else(|| self.function_modules.get(&function).copied())
            .or(self.default_module)
            .ok_or_else(|| format!("no module registered for external function {function}"))
    }

    fn dispatch(
        &mut self,
        module_id: Uuid,
        function: Uuid,
        args: &[(Uuid, Value)],
    ) -> Result<CallResult, String> {
        self.bridge
            .arora_call(Call {
                module_id: Some(module_id),
                id: function,
                args: args
                    .iter()
                    .map(|(id, value)| StructureField {
                        id: *id,
                        value: Box::new(value.clone()),
                    })
                    .collect(),
            })
            .map_err(|e| format!("module call failed: {e}"))
    }
}

impl NodeFunctions for ModuleFunctions<'_> {
    fn call(&mut self, function: Uuid, args: &[(Uuid, Value)]) -> Result<Value, String> {
        let module = self.module(None, function)?;
        Ok(self.dispatch(module, function, args)?.ret)
    }

    fn call_module(
        &mut self,
        module: Option<Uuid>,
        function: Uuid,
        args: &[(Uuid, Value)],
    ) -> Result<Value, String> {
        let module = self.module(module, function)?;
        Ok(self.dispatch(module, function, args)?.ret)
    }

    fn call_module_with_outputs(
        &mut self,
        module: Option<Uuid>,
        function: Uuid,
        args: &[(Uuid, Value)],
    ) -> Result<(Value, Vec<(Uuid, Value)>), String> {
        let module = self.module(module, function)?;
        let result = self.dispatch(module, function, args)?;
        Ok((
            result.ret,
            result
                .mutated
                .into_iter()
                .map(|field| (field.id, *field.value))
                .collect(),
        ))
    }
}

/// A [`CallBridge`] answering the three modules' calls in-process and passing
/// every other call, and the callables, to the bridge it wraps.
pub struct Bridge<'a> {
    module: &'a mut DataflowNodes,
    inner: &'a mut dyn CallBridge,
}

impl CallBridge for Bridge<'_> {
    fn arora_call(&mut self, call: Call) -> Result<CallResult, CallError> {
        if is_own(call.module_id) {
            self.module.call(call, &mut *self.inner)
        } else {
            self.inner.arora_call(call)
        }
    }

    /// A call of the module is answered in-process, its arguments borrowed.
    fn arora_call_borrowed(
        &mut self,
        module_id: Option<Uuid>,
        id: Uuid,
        args: &[(Uuid, &Value)],
    ) -> Result<CallResult, CallError> {
        if is_own(module_id) {
            self.module.call_borrowed(id, args, &mut *self.inner)
        } else {
            self.inner.arora_call_borrowed(module_id, id, args)
        }
    }

    /// Registers `callable` with the module, so it is called through a
    /// bridge over it, which answers the module's calls. A callable the
    /// wrapped bridge holds would be called through the wrapped bridge, which
    /// does not.
    fn arora_register_callable(&mut self, callable: std::rc::Rc<dyn Callable>) -> CallableId {
        let module = &mut *self.module;
        let id = CALLABLE_IDS + module.next_callable;
        module.next_callable += 1;
        module.callables.insert(id, callable);
        CallableId { id }
    }

    fn arora_unregister_callable(&mut self, callable_id: &CallableId) {
        if self.module.callables.remove(&callable_id.id).is_none() {
            self.inner.arora_unregister_callable(callable_id)
        }
    }

    fn arora_call_indirect(&mut self, callable_id: &CallableId) -> Result<Value, CallError> {
        match self.module.callables.get(&callable_id.id).cloned() {
            Some(callable) => callable.call(self),
            None => self.inner.arora_call_indirect(callable_id),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The scalar fast path answers a tree's call (no node name) exactly as
    /// the general evaluation answers the same call under a node name, to the
    /// bit: every kind it serves, on random arguments (`f32` with NaN,
    /// infinities, signed zeros and subnormals; `f64`, `i32`, booleans,
    /// arrays, optionals, absent operands), compared by their debug text and
    /// the bits of an `f32` answer. Ported from nao-rl's check of the same.
    #[test]
    fn the_scalar_fast_path_answers_as_the_general_evaluation() {
        struct NoModules;
        impl CallBridge for NoModules {
            fn arora_call(&mut self, _: Call) -> Result<CallResult, CallError> {
                Err(CallError::Generic {
                    message: "none".into(),
                })
            }
            fn arora_register_callable(&mut self, _: std::rc::Rc<dyn Callable>) -> CallableId {
                CallableId { id: u64::MAX }
            }
            fn arora_unregister_callable(&mut self, _: &CallableId) {}
            fn arora_call_indirect(&mut self, _: &CallableId) -> Result<Value, CallError> {
                Err(CallError::Generic {
                    message: "none".into(),
                })
            }
        }
        /// xorshift
        struct Rng(u64);
        impl Rng {
            fn next(&mut self) -> u64 {
                self.0 ^= self.0 << 13;
                self.0 ^= self.0 >> 7;
                self.0 ^= self.0 << 17;
                self.0
            }
            fn below(&mut self, n: u64) -> u64 {
                self.next() % n
            }
            fn f32(&mut self) -> f32 {
                match self.below(12) {
                    0 => f32::NAN,
                    1 => f32::INFINITY,
                    2 => f32::NEG_INFINITY,
                    3 => 0.0,
                    4 => -0.0,
                    5 => f32::from_bits(self.below(0x007f_ffff) as u32 + 1),
                    6 => f32::EPSILON * (self.below(3) as f32 - 1.0),
                    7 => (self.below(9) as f32) - 4.0,
                    _ => f32::from_bits(self.next() as u32),
                }
            }
            fn value(&mut self) -> Option<Value> {
                Some(match self.below(14) {
                    0 => return None,
                    1 => Value::F64(self.f32() as f64 * 1.000_000_1),
                    2 => Value::I32(self.below(11) as i32 - 5),
                    3 => Value::Boolean(self.below(2) == 1),
                    4 => Value::ArrayF32((0..self.below(5)).map(|_| self.f32()).collect()),
                    5 => Value::Option(Some(Box::new(Value::F32(self.f32())))),
                    6 => Value::Option(None),
                    7 => Value::Unit,
                    _ => Value::F32(self.f32()),
                })
            }
        }
        fn text(result: &Result<CallResult, CallError>) -> String {
            match result {
                Ok(result) => {
                    let bits = match &result.ret {
                        Value::F32(x) => format!(" bits {:08x}", x.to_bits()),
                        _ => String::new(),
                    };
                    format!("{:?}{bits} {:?}", result.ret, result.mutated)
                }
                Err(e) => format!("error {e}"),
            }
        }
        let kinds: [(Kind, &[&str]); 15] = [
            (Kind::Add, &["operand_0", "operand_1", "operand_2"]),
            (Kind::Multiply, &["operand_0", "operand_1", "operand_2"]),
            (Kind::Min, &["operand_0", "operand_1", "operand_2"]),
            (Kind::Max, &["operand_0", "operand_1", "operand_2"]),
            (Kind::Subtract, &["lhs", "rhs"]),
            (Kind::Divide, &["lhs", "rhs"]),
            (Kind::Abs, &["in"]),
            (Kind::Sqrt, &["in"]),
            (Kind::And, &["lhs", "rhs"]),
            (Kind::Or, &["lhs", "rhs"]),
            (Kind::Not, &["in"]),
            (Kind::GreaterThan, &["lhs", "rhs"]),
            (Kind::LessThan, &["lhs", "rhs"]),
            (Kind::If, &["cond", "then", "else"]),
            (Kind::VectorIndex, &["v", "index"]),
        ];
        // A plan as generated code holds it: its packed parts, read back.
        fn rebuild(plan: &ScalarPlan) -> ScalarPlan {
            let (kind, ports, order, arguments, operands) = plan.packed();
            assert!(plan.rust().contains(&format!(
                "<{kind}, 0x{ports:x}, 0x{order:x}, {arguments}, {operands}>"
            )));
            ScalarPlan::from_packed(kind, ports, order, arguments, operands)
        }
        let mut nodes = DataflowNodes::new();
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        let mut differences = Vec::new();
        let mut planned = 0;
        for (kind, ports) in &kinds {
            let function = function_id(kind);
            for case in 0..2000 {
                let count = if ports[0].starts_with("operand") {
                    1 + rng.below(ports.len() as u64) as usize
                } else {
                    ports.len()
                };
                let args: Vec<(Uuid, Value)> = ports[..count]
                    .iter()
                    .filter_map(|port| Some((input_param(port), rng.value()?)))
                    .collect();
                let fast: Vec<(Uuid, &Value)> = args.iter().map(|(id, v)| (*id, v)).collect();
                let site = Value::String(format!("check{case}"));
                let mut general: Vec<(Uuid, &Value)> = vec![(node_param(), &site)];
                general.extend(fast.iter().copied());
                let a = text(&nodes.call_borrowed(function, &fast, &mut NoModules));
                let b = text(&nodes.call_borrowed(function, &general, &mut NoModules));
                if a != b {
                    differences.push(format!("{kind:?} {args:?}\n  fast {a}\n  general {b}"));
                }
                // The plan, resolved once as a compiled tree holds it, where
                // it answers.
                let parameters: Vec<Uuid> = args.iter().map(|(id, _)| *id).collect();
                if let Some(plan) = scalar_plan(function, &parameters) {
                    let lent: Vec<Option<&Value>> = args.iter().map(|(_, v)| Some(v)).collect();
                    // The plan as generated code holds it, rebuilt from
                    // the constant expression it writes, answers alike.
                    let rebuilt = rebuild(&plan);
                    assert_eq!(
                        text(&Ok(CallResult {
                            ret: rebuilt.eval(&lent).unwrap_or(Value::Unit),
                            mutated: Vec::new(),
                        })),
                        text(&Ok(CallResult {
                            ret: plan.eval(&lent).unwrap_or(Value::Unit),
                            mutated: Vec::new(),
                        })),
                        "{kind:?}: the plan {} rebuilt",
                        plan.rust()
                    );
                    if let Some(ret) = plan.eval(&lent) {
                        planned += 1;
                        let c = text(&Ok(CallResult {
                            ret,
                            mutated: Vec::new(),
                        }));
                        if c != b {
                            differences
                                .push(format!("{kind:?} {args:?}\n  plan {c}\n  general {b}"));
                        }
                    }
                }
                if case % 500 == 499 {
                    nodes.retain_sites(|_| false);
                }
            }
        }
        assert!(planned > 10_000, "the plans answered {planned} calls");
        assert!(
            differences.is_empty(),
            "{} differences, the first: {}",
            differences.len(),
            differences
                .iter()
                .take(5)
                .cloned()
                .collect::<Vec<_>>()
                .join("\n")
        );
    }

    /// Each node kind's function is described under the module it belongs
    /// to, as are `select` and `external` under [`DATAFLOW`], and the three
    /// modules' functions have distinct ids.
    #[test]
    fn each_function_is_described_under_its_module() {
        let index = function_index();
        for kind in KINDS {
            let described = &index[&function_id(kind)];
            assert_eq!(described.module_id, module_of(kind).id, "{kind:?}");
            assert_eq!(described.function_name, kind_name(kind), "{kind:?}");
        }
        assert_eq!(index[&select_function()].module_id, DATAFLOW.id);
        assert_eq!(index[&external_function()].module_id, DATAFLOW.id);
        assert_eq!(
            index.len(),
            KINDS.len() + 2,
            "every function has its own id"
        );
        assert_eq!(module_of(&Kind::Vec3Cross), GEOMETRY);
        assert_eq!(module_of(&Kind::InverseKinematics), KINEMATICS);
        assert_eq!(module_of(&Kind::UrdfFk), KINEMATICS);
        assert_eq!(module_of(&Kind::Add), DATAFLOW);
    }
}
