mod activity;
pub mod behavior;
#[cfg(test)]
mod call_expression_tests;
pub mod compiled;
pub mod core_nodes;
pub mod detached;
#[cfg(test)]
mod detached_tests;
pub mod display;
pub mod error;
pub mod graph;
mod id_hash;
pub mod nodes;
#[cfg(test)]
mod read_tests;
pub mod readable;
mod scatter;
pub mod schema;
pub mod schema_groot;
#[cfg(test)]
mod tests;
pub mod text;
mod trace;
#[cfg(test)]
mod trace_tests;
pub mod tree_node;
pub mod variable;
pub use arora_behavior::{FunctionIndex, ModuleFunction};
use detached::Detached;
pub use detached::DetachedPlan;

use crate::display::{stated_id, Names};
use crate::variable::{is_tree_local, VariableCell, VariableResolver};
use arora_behavior::Status;
use arora_behavior_tree_types::TickId;
use arora_types::call::{CallBridge, CallError, Callable, CallableId};
use arora_types::record::module::frozen::Function;
use arora_types::record::ty::{FrozenTy, PrimitiveKind};
use arora_types::AroraType;
use arora_types::{
    call::Call,
    value::{ConversionError, Value},
};
use error::BehaviorTreeError;
use schema::{CallExpression, Expression, Node, NodeParameterId, _RET_PARAM_ID};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    rc::Rc,
};
use uuid::Uuid;

use crate::nodes::{
    EQUAL_A_PARAM_ID, EQUAL_B_PARAM_ID, EQUAL_FUNCTION_ID, FAIL_FUNCTION_ID, FALLBACK_FUNCTION_ID,
    FALLBACK_STAR_CURRENT_INDEX_PARAM_ID, FALLBACK_STAR_FUNCTION_ID, INVERTER_FUNCTION_ID,
    IS_TRUE_FUNCTION_ID, IS_TRUE_VALUE_PARAM_ID, PARALLEL_FUNCTION_ID, RETRY_ATTEMPTS_PARAM_ID,
    RETRY_FUNCTION_ID, RETRY_NUM_ATTEMPTS_PARAM_ID, RUN_CALL_FUNCTION_ID, RUN_CALL_PARAM_ID,
    RUN_FUNCTION_ID, RUN_STATUS_FUNCTION_ID, RUN_STATUS_LATCH_PARAM_ID, RUN_STATUS_OUT_PARAM_ID,
    SCATTER_FUNCTION_ID, SCATTER_KEYS_PARAM_ID, SCATTER_VALUES_PARAM_ID, SEQ_FUNCTION_ID,
    SEQ_STAR_CURRENT_INDEX_PARAM_ID, SEQ_STAR_FUNCTION_ID, SUCCEED_FUNCTION_ID,
    TIMEOUT_FUNCTION_ID, TIMEOUT_SECONDS_PARAM_ID, TIMEOUT_STARTED_PARAM_ID, TIMEOUT_T_PARAM_ID,
    UNPACK_FUNCTION_ID, UNPACK_OUT_PARAM_IDS, UNPACK_VALUES_PARAM_ID,
};

// Runtime.
//====================================================================
/// The behavior tree, binding all nodes, variables and types together.
pub struct BehaviorTree {
    /// The root node from which the tree stems.
    root: Rc<Node>,
    /// All the nodes, indexed by their ID.
    node_index: HashMap<Uuid, Rc<Node>>,
    /// The local variables.
    variables: Rc<RefCell<HashMap<Uuid, VariableCell>>>,
    /// Variables associated to node arguments (node, arg).
    node_arg_variables: Rc<crate::id_hash::IdMap<NodeParameterId, VariableCell>>,
    /// Each `Unpack` and `Scatter` node's outputs, bound at load.
    outputs: HashMap<Uuid, Outputs>,
    /// The nodes no node holds, evaluated when what they output is read.
    detached: Rc<Detached>,
    /// The names of the variables the tree was loaded with, by id: a tree
    /// built from a graph names each variable by the key it binds.
    variable_names: HashMap<Uuid, String>,
    /// What each tick does, recorded while a trace runs.
    record: Rc<trace::TickRecord>,
    /// Which nodes are active, to halt the ones a tick leaves.
    activity: Rc<activity::Activity>,
}

/// Where a data node writes, bound when the tree is loaded.
#[derive(Clone)]
pub(crate) enum Outputs {
    /// An `Unpack` node's output cells, by port index up to its last bound
    /// port: `None` for an unbound port.
    Ports(Rc<[Option<VariableCell>]>),
    /// A `Scatter` node's key prefix, and the slots its keys resolved to.
    Keys(Rc<scatter::Scatter>),
}

impl BehaviorTree {
    /// How the tree's detached nodes are evaluated, once it is lowered.
    pub fn detached_plan(&self) -> DetachedPlan {
        self.detached.plan()
    }

    /// How many times the detached node `id` has called its function.
    pub fn detached_calls(&self, id: Uuid) -> Option<u64> {
        self.detached.calls(id)
    }

    /// Observe the detached nodes among `ids`: from the next lowering on,
    /// each is brought up to date at every tick, after the tree ticks, as a
    /// sink is, whether or not a node reads it. A host showing what every
    /// node of a graph computes observes them all.
    pub fn observe_detached(&self, ids: impl IntoIterator<Item = Uuid>) {
        self.detached.observe(ids);
    }

    /// The outputs of the detached node `id` after its last call, by port:
    /// its return value under [`_RET_PARAM_ID`], and each mutable parameter
    /// under its id. `None` for a node that is not detached or has not been
    /// called yet.
    pub fn detached_outputs(&self, id: Uuid) -> Option<HashMap<Uuid, Value>> {
        self.detached.outputs(id)
    }

    /// The output `port` of the detached node `id` after its last call: its
    /// return value for [`_RET_PARAM_ID`]. `None` as for
    /// [`detached_outputs`](Self::detached_outputs), or for a port the node
    /// has not output.
    pub fn detached_output(&self, id: Uuid, port: Uuid) -> Option<Value> {
        self.detached.output(id, port)
    }

    /// The value the cell of `node`'s argument `parameter` holds: what a node
    /// reading `@node.parameter` reads. A detached node's argument bound to a
    /// store key has a cell of its own, apart from the key: the port the key
    /// is published from. `None` for an argument the tree does not have, or a
    /// cell that holds nothing.
    pub fn argument_value(&self, node: Uuid, parameter: Uuid) -> Option<Value> {
        self.node_arg_variables
            .get(&NodeParameterId { node, parameter })
            .and_then(VariableCell::get)
    }

    /// The outputs of node `id` as they stand, by port, from the cells that
    /// hold them: its return value under [`_RET_PARAM_ID`], and each
    /// parameter it writes — a mutable parameter of its function in
    /// `functions`, or one a native node writes. A return no cell keeps is
    /// `returned`, the value the node last returned. An output that holds
    /// nothing is left out.
    pub(crate) fn outputs_of(
        &self,
        id: Uuid,
        functions: &FunctionIndex,
        returned: Option<&Value>,
    ) -> Vec<(Uuid, Value)> {
        let Some(node) = self.node_index.get(&id) else {
            return Vec::new();
        };
        let written = functions.get(&node.function).map_or_else(
            || detached::native_writes(node.function).to_vec(),
            |function| {
                function
                    .function
                    .parameters
                    .iter()
                    .filter(|(_, parameter)| parameter.mutable)
                    .map(|(id, _)| *id)
                    .collect()
            },
        );
        let has_return_cell = self.node_arg_variables.contains_key(&NodeParameterId {
            node: id,
            parameter: _RET_PARAM_ID,
        });
        let mut outputs: Vec<(Uuid, Value)> = std::iter::once(_RET_PARAM_ID)
            .chain(written)
            .filter_map(|port| Some((port, self.argument_value(id, port)?)))
            .collect();
        if let (false, Some(returned)) = (has_return_cell, returned) {
            outputs.push((_RET_PARAM_ID, returned.clone()));
        }
        outputs
    }

    /// Set the cell of `node`'s argument `parameter` to `value`, as a write
    /// of the node would: a host restoring a node's state into a tree built
    /// again from a changed node. Returns whether the tree has the argument.
    pub fn set_argument_value(&self, node: Uuid, parameter: Uuid, value: Option<Value>) -> bool {
        match self
            .node_arg_variables
            .get(&NodeParameterId { node, parameter })
        {
            Some(cell) => {
                cell.set_opt(value);
                true
            }
            None => false,
        }
    }

    /// The tree's detached nodes as text, one per line, in the order the tree
    /// lists them.
    pub fn display_detached(&self, names: Names) -> String {
        self.detached
            .nodes()
            .iter()
            .map(|node| format!("{}\n", node.display(names)))
            .collect()
    }

    /// Find who reads which detached node, against `functions`. The attached
    /// nodes are the root and the nodes it holds: a loose node that is not
    /// detached is inert, and writes nothing.
    fn lower_detached(&self, functions: &FunctionIndex) -> Result<(), BehaviorTreeError> {
        let mut attached: Vec<Rc<Node>> = Vec::new();
        let mut seen = HashSet::new();
        let mut held = vec![self.root.clone()];
        while let Some(node) = held.pop() {
            if seen.insert(node.id) {
                held.extend(
                    node.children
                        .iter()
                        .flatten()
                        .filter_map(|child| self.node_index.get(child).cloned()),
                );
                attached.push(node);
            }
        }
        self.detached.lower(
            functions,
            &attached,
            &self.variables.borrow(),
            &self.node_arg_variables,
        )
    }

    /// Tick `root` once, its detached nodes around it: they are out of date
    /// until read, and the sinks are brought up to date and written after the
    /// tree has ticked, whether or not the tree failed. The tick reports the
    /// tree's error first, then the sinks'.
    fn tick_root(
        &self,
        root: &TickId,
        caller: &mut dyn CallBridge,
    ) -> Result<Status, BehaviorTreeError> {
        self.detached.begin_tick();
        let status = root.tick(caller);
        for halted in self.activity.end_tick(&self.root, &self.node_index) {
            self.halt(halted);
        }
        let variables = self.variables.borrow();
        let calls = FunctionIndex::new();
        let sinks = self.detached.tick_sinks(
            Scope {
                variables: &variables,
                node_parameters_variables: &self.node_arg_variables,
                calls: &calls,
            },
            caller,
        );
        let status = status?;
        sinks?;
        Ok(status)
    }

    /// Reset what `node` holds for an activation, as it is halted: a
    /// `sequence_star` or a `fallback_star` starts again at its first child,
    /// a `retry` has made no attempt, which a key bound to its `attempts`
    /// says, and a `timeout` has not started. Each takes the value its state
    /// is seeded with.
    fn halt(&self, node: Uuid) {
        let Some(function) = self.node_index.get(&node).map(|node| node.function) else {
            return;
        };
        if !matches!(
            function,
            SEQ_STAR_FUNCTION_ID
                | FALLBACK_STAR_FUNCTION_ID
                | RETRY_FUNCTION_ID
                | TIMEOUT_FUNCTION_ID
        ) {
            return;
        }
        let Some((parameter, seed)) = crate::text::seed(function) else {
            return;
        };
        if let Some(cell) = self
            .node_arg_variables
            .get(&NodeParameterId { node, parameter })
        {
            cell.set(seed);
        }
    }

    /// Take over the state `previous` holds for every node of this tree that
    /// `fresh` does not name: a tree built again from a changed graph goes on
    /// where the previous one was for the nodes the change left in place.
    ///
    /// A node's state is the tree-local cells its arguments hold — a literal
    /// argument's cell, which a node such as `seq_star` advances, and the
    /// tree-local variables it reads or writes. Each such cell takes the value
    /// it holds in `previous`, which gives up that value: `previous` is the
    /// tree being replaced. A cell bound to another node's argument is that
    /// node's to carry, and a store-backed cell holds nothing of the tree's. A
    /// tree-local variable that only fresh nodes read starts afresh with them.
    pub fn keep_state(&self, previous: &BehaviorTree, fresh: &HashSet<Uuid>) {
        let mut read = HashSet::new();
        for node in self.node_index.values() {
            if fresh.contains(&node.id) {
                continue;
            }
            for (parameter, expression) in &node.arguments {
                variable_ids_in(expression, &mut read);
                match selected_source(expression) {
                    Expression::VariableId(_) => {}
                    Expression::Value(_) | Expression::Uuid(_) | Expression::Call(_) => {
                        let at = NodeParameterId {
                            node: node.id,
                            parameter: *parameter,
                        };
                        if let Some(held) = previous
                            .node_index
                            .get(&node.id)
                            .and_then(|previous| previous.arguments.get(parameter))
                        {
                            take_call_site_cells(expression, held);
                        }
                        if let (Some(cell), Some(held)) = (
                            self.node_arg_variables.get(&at),
                            previous.node_arg_variables.get(&at),
                        ) {
                            take_local(cell, held);
                        }
                    }
                    // Another node's argument, or a cell the tree was built
                    // with: not this node's to carry. `selected_source` has
                    // unwrapped every selection.
                    Expression::NodeArgument(_)
                    | Expression::Variable(_)
                    | Expression::Select { .. } => {}
                }
            }
        }
        self.activity.keep(&previous.activity, |id| {
            !fresh.contains(id) && self.node_index.contains_key(id)
        });
        let (cells, held) = (self.variables.borrow(), previous.variables.borrow());
        for variable in read {
            if let (Some(cell), Some(held)) = (cells.get(&variable), held.get(&variable)) {
                take_local(cell, held);
            }
        }
    }
}

/// Every variable `expression` names by id, at any depth: a call's arguments
/// and a selection's source included.
fn variable_ids_in(expression: &Expression, found: &mut HashSet<Uuid>) {
    match expression {
        Expression::VariableId(id) => {
            found.insert(*id);
        }
        Expression::Select { source, .. } => variable_ids_in(source, found),
        Expression::Call(call) => {
            let parts = [&call.module, &call.function].into_iter().chain(
                call.arguments
                    .iter()
                    .flat_map(|(parameter, argument)| [parameter, argument]),
            );
            for part in parts {
                variable_ids_in(part, found);
            }
        }
        _ => {}
    }
}

/// The expression a selection reads, through any nesting; `expression`
/// itself when it is not a selection.
fn selected_source(expression: &Expression) -> &Expression {
    match expression {
        Expression::Select { source, .. } => selected_source(source),
        expression => expression,
    }
}

/// Move `held`'s value into `cell` when both are tree-local, leaving `held`
/// the value `cell` had.
fn take_local(cell: &VariableCell, held: &VariableCell) {
    if let (VariableCell::Local(cell), VariableCell::Local(held)) = (cell, held) {
        cell.swap(held);
    }
}

pub struct BehaviorTreeRuntime<'a> {
    caller: &'a mut dyn CallBridge,
    tick: TickId,
    tree: &'a BehaviorTree,
}

impl<'a> BehaviorTreeRuntime<'a> {
    pub fn setup(
        tree: &'a BehaviorTree,
        functions: &FunctionIndex,
        caller: &'a mut dyn CallBridge,
        trace: bool,
    ) -> Result<Self, BehaviorTreeError> {
        let (tick, _) = register_ticks(tree, functions, caller, trace)?;
        Ok(Self { caller, tick, tree })
    }

    pub fn tick(&mut self) -> Result<Status, BehaviorTreeError> {
        self.tree.tick_root(&self.tick, self.caller)
    }
}

/// A behavior tree lowered onto a caller: every node's tick function registered
/// as an engine callable, ready to tick — **one tick at a time** (one arora
/// runtime tick is one behavior-tree tick). Holds the tree (its variable cells
/// back the registered ticks) and the callable ids, so the registration can be
/// [`unregister`](Self::unregister)ed when the lowering is replaced — without
/// it, every re-lowering would leak its callables in the engine.
pub struct LoweredTree {
    root: TickId,
    callables: Vec<CallableId>,
    /// Keeps the tree's shared cells alive for the registered tick functions.
    tree: BehaviorTree,
}

/// Lower `tree` onto `caller`: register every node's tick function and return
/// the ready-to-tick [`LoweredTree`].
///
/// Each node calling a module function resolves it against `functions` here,
/// once: the lowered tree calls the module the index names, with the
/// signature it describes, until the tree is lowered again. A node whose
/// function the index does not have fails when it ticks, with
/// [`CallError::FunctionNotFound`].
pub fn lower_behavior_tree(
    tree: BehaviorTree,
    functions: &FunctionIndex,
    caller: &mut dyn CallBridge,
    trace: bool,
) -> Result<LoweredTree, BehaviorTreeError> {
    let (root, callables) = register_ticks(&tree, functions, caller, trace)?;
    Ok(LoweredTree {
        root,
        callables,
        tree,
    })
}

impl LoweredTree {
    /// Tick the tree **once**: every reactive pass drills through the ready
    /// children and returns the root's status — [`Status::Running`] means "see
    /// you next tick", never "spin".
    pub fn tick(&self, caller: &mut dyn CallBridge) -> Result<Status, BehaviorTreeError> {
        self.tree.tick_root(&self.root, caller)
    }

    /// The lowered tree, for callers that inspect its cells.
    pub fn tree(&self) -> &BehaviorTree {
        &self.tree
    }

    /// Unregister every callable this lowering registered. Call when replacing
    /// the lowering (an edit re-lowers); the engine forgets the old ticks.
    pub fn unregister(&self, caller: &mut dyn CallBridge) {
        for callable in &self.callables {
            caller.arora_unregister_callable(callable);
        }
    }
}

/// Lower `tree`'s detached nodes and register every attached node's tick
/// function on `caller`: the root's tick, and every callable registered. A
/// tree that does not lower leaves nothing registered: the callables
/// registered before the refusal are unregistered.
fn register_ticks(
    tree: &BehaviorTree,
    functions: &FunctionIndex,
    caller: &mut dyn CallBridge,
    trace: bool,
) -> Result<(TickId, Vec<CallableId>), BehaviorTreeError> {
    tree.lower_detached(functions)?;
    let mut callables = Vec::new();
    let root = setup_tick_function(
        tree.root.clone(),
        &tree.node_index,
        functions,
        tree.variables.clone(),
        tree.node_arg_variables.clone(),
        tree.detached.clone(),
        &tree.outputs,
        &tree.record,
        &tree.activity,
        caller,
        if trace {
            TraceTick::YesAll
        } else {
            TraceTick::No
        },
        &mut callables,
    )
    .map(|child| child.id);
    match root {
        Ok(root) => Ok((root, callables)),
        Err(error) => {
            for callable in &callables {
                caller.arora_unregister_callable(callable);
            }
            Err(error)
        }
    }
}

/// Runs a behavior tree until it reaches the status success or failure.
///
/// A convenience for trees that terminate (tests, scripts): the reactive model
/// is one tick per runtime tick ([`LoweredTree::tick`]); this drains ticks
/// back-to-back instead, so a tree waiting on outside state (e.g. the `run`
/// builtin) would spin forever here.
pub fn run_behavior_tree(
    behavior: &BehaviorTree,
    functions: &FunctionIndex,
    caller: &mut dyn CallBridge,
    trace: bool,
) -> Result<Status, BehaviorTreeError> {
    let mut runtime = BehaviorTreeRuntime::setup(behavior, functions, caller, trace)?;
    let mut status = Status::Running;
    while status == Status::Running {
        status = runtime.tick()?;
    }
    Ok(status)
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum TraceTick {
    YesAll,
    No,
}

#[allow(clippy::too_many_arguments)]
fn setup_tick_function(
    node: Rc<Node>,
    node_index: &HashMap<Uuid, Rc<Node>>,
    functions: &FunctionIndex,
    variables: Rc<RefCell<HashMap<Uuid, VariableCell>>>,
    node_arg_variables: Rc<crate::id_hash::IdMap<NodeParameterId, VariableCell>>,
    detached: Rc<Detached>,
    outputs: &HashMap<Uuid, Outputs>,
    record: &Rc<trace::TickRecord>,
    activity: &Rc<activity::Activity>,
    caller: &mut dyn CallBridge,
    trace: TraceTick,
    // Every callable registered on behalf of this (sub)tree, collected so the
    // registration can be undone when the lowering is replaced.
    callables: &mut Vec<CallableId>,
) -> Result<Child, BehaviorTreeError> {
    let nof_children = node
        .children
        .as_ref()
        .map(|children| children.len())
        .unwrap_or(0);
    let mut children_ticks: Vec<TickId> = Vec::with_capacity(nof_children);
    let mut direct: Vec<Child> = Vec::with_capacity(nof_children);
    if let Some(children) = &node.children {
        for child_id in children {
            let child_node = node_index
                .get(child_id)
                .ok_or(BehaviorTreeError::ChildNodeNotFound {
                    node: node.id,
                    child: *child_id,
                })?
                .clone();
            let tick_function_with_id = setup_tick_function(
                child_node.clone(),
                node_index,
                functions,
                variables.clone(),
                node_arg_variables.clone(),
                detached.clone(),
                outputs,
                record,
                activity,
                caller,
                trace,
                callables,
            )?;
            children_ticks.push(tick_function_with_id.id);
            direct.push(tick_function_with_id);
        }
    }
    let argument_order: Rc<[Uuid]> =
        crate::display::ordered(&node.arguments, functions.get(&node.function))
            .into_iter()
            .map(|(parameter, _)| parameter)
            .collect();
    let tick_function: Rc<TickFunction> = Rc::new(TickFunction {
        node: node.clone(),
        function: functions.get(&node.function).cloned(),
        calls: Rc::new(call_signatures(&node, functions)?),
        argument_order: argument_order.clone(),
        plan: argument_order
            .iter()
            .map(|parameter| ArgPlan {
                expression: node.arguments[parameter].clone(),
                cell: node_arg_variables
                    .get(&NodeParameterId {
                        node: node.id,
                        parameter: *parameter,
                    })
                    .cloned(),
                optional: functions
                    .get(&node.function)
                    .is_some_and(|f| is_optional(&f.function, parameter)),
            })
            .collect(),
        locals: variables.to_owned(),
        node_arg_variables: node_arg_variables.to_owned(),
        pulls: detached.pulls(&node.id),
        detached,
        outputs: outputs.get(&node.id).cloned(),
        children: children_ticks,
        direct,
        record: record.clone(),
        activated: functions
            .get(&node.function)
            .and_then(|function| activated_parameter(&node, &function.function)),
        activity: activity.clone(),
        trace,
    });
    let callable_id = caller.arora_register_callable(tick_function.clone());
    let tick = TickId {
        callable_id: callable_id.id,
    };
    callables.push(callable_id);
    Ok(Child {
        id: tick,
        f: tick_function,
    })
}

/// A child node: its tick id (what a module function's `children` receive), and its tick function, which its parent
/// ticks directly rather than through the engine's callable registry and a `Value` round trip (perf; the same tick,
/// the same error, as `CallableId::tick` gives).
#[derive(Clone)]
struct Child {
    id: TickId,
    f: Rc<TickFunction>,
}

impl Tickable for Child {
    fn tick(&self, caller: &mut dyn CallBridge) -> Result<Status, BehaviorTreeError> {
        self.f
            .tick(caller)
            .map_err(|e| BehaviorTreeError::CallError(Into::<CallError>::into(e)))
    }
}

/// Whether `function` is a node this crate ticks natively — a control node, a
/// status leaf, a task-run node, a core string node or a data node — rather
/// than a module function the function index resolves.
pub(crate) fn is_native(function: Uuid) -> bool {
    matches!(
        function,
        SUCCEED_FUNCTION_ID
            | FAIL_FUNCTION_ID
            | RUN_FUNCTION_ID
            | SEQ_FUNCTION_ID
            | SEQ_STAR_FUNCTION_ID
            | FALLBACK_FUNCTION_ID
            | PARALLEL_FUNCTION_ID
            | RETRY_FUNCTION_ID
            | INVERTER_FUNCTION_ID
            | FALLBACK_STAR_FUNCTION_ID
            | TIMEOUT_FUNCTION_ID
            | IS_TRUE_FUNCTION_ID
            | RUN_CALL_FUNCTION_ID
            | RUN_STATUS_FUNCTION_ID
            | EQUAL_FUNCTION_ID
            | UNPACK_FUNCTION_ID
            | SCATTER_FUNCTION_ID
    ) || core_nodes::core_node_parameters(function).is_some()
}

/// Tick the native nodes (see [`is_native`]) — the control nodes, the status
/// leaves, the task-run nodes, the data nodes `Equal`, `Unpack` and `Scatter`
/// and the core string nodes ([`core_nodes`]) — without consulting the
/// function index or the wasm engine. Children are ticked through their registered tick functions
/// ([`Tickable for TickId`]). Returns `Some(status)` for a built-in node and
/// `None` for any other function (which the caller dispatches via the engine).
fn tick_builtin(
    caller: &mut dyn CallBridge,
    scope: Scope,
    outputs: Option<&Outputs>,
    child_tick_ids: &[Child],
    node: &Node,
    first: bool,
    resolved: (&[Uuid], &[ArgPlan]),
) -> Result<Option<Status>, BehaviorTreeError> {
    // An argument's value: a call or a selection is computed, a selection
    // applying its path, and any other argument reads the argument's cell, as
    // a module leaf's does, which an output bound to this input writes. A
    // call's result is kept in the argument's cell, as a module leaf keeps
    // it, for a node that reads this argument.
    let argument = |caller: &mut dyn CallBridge, parameter: Uuid| {
        let node_parameter = NodeParameterId {
            node: node.id,
            parameter,
        };
        // the argument as lowering resolved it (perf: no hash lookups), else looked up
        let (expression, cell) = match resolved.0.iter().position(|p| *p == parameter) {
            Some(at) => (&resolved.1[at].expression, resolved.1[at].cell.as_ref()),
            None => (
                node.arguments.get(&parameter).ok_or_else(|| {
                    BehaviorTreeError::InconsistentTreeError {
                        message: format!("{node_parameter} has no argument"),
                    }
                })?,
                scope.node_parameters_variables.get(&node_parameter),
            ),
        };
        let value = match (expression, cell) {
            (Expression::Call(_) | Expression::Select { .. }, _) | (_, None) => {
                compute_expression(scope, expression, caller, &node_parameter)?
            }
            (_, Some(cell)) => cell.get_or_unit(),
        };
        if let (Expression::Call(_), Some(cell)) = (expression, cell) {
            cell.set_opt(Some(value.clone()).filter(|value| *value != Value::Unit));
        }
        Ok::<_, BehaviorTreeError>(value)
    };
    let status = match node.function {
        EQUAL_FUNCTION_ID => {
            if argument(caller, EQUAL_A_PARAM_ID)? == argument(caller, EQUAL_B_PARAM_ID)? {
                Status::Success
            } else {
                Status::Failure
            }
        }
        UNPACK_FUNCTION_ID => {
            let Some(Outputs::Ports(outputs)) = outputs else {
                return Err(BehaviorTreeError::InconsistentTreeError {
                    message: format!("Unpack node {} has no bound outputs", node.id),
                });
            };
            match argument(caller, UNPACK_VALUES_PARAM_ID)?.into_elements() {
                Ok(values) if values.len() >= outputs.len() => {
                    // A slot notifies a change only when the value moves
                    // (the `Slot` contract), so a held value costs none.
                    for (cell, value) in outputs.iter().zip(values) {
                        if let Some(cell) = cell.as_ref().filter(|_| value != Value::Unit) {
                            cell.set(value);
                        }
                    }
                    Status::Success
                }
                _ => Status::Failure,
            }
        }
        SCATTER_FUNCTION_ID => {
            let Some(Outputs::Keys(scatter)) = outputs else {
                return Err(BehaviorTreeError::InconsistentTreeError {
                    message: format!("Scatter node {} is not bound", node.id),
                });
            };
            scatter.write(
                argument(caller, SCATTER_KEYS_PARAM_ID)?,
                argument(caller, SCATTER_VALUES_PARAM_ID)?,
            )?
        }
        SUCCEED_FUNCTION_ID => Status::Success,
        FAIL_FUNCTION_ID => Status::Failure,
        RUN_FUNCTION_ID => Status::Running,
        SEQ_FUNCTION_ID => {
            let mut status = Status::Success;
            for child in child_tick_ids {
                match child.tick(caller)? {
                    Status::Success => continue,
                    Status::Failure => {
                        status = Status::Failure;
                        break;
                    }
                    Status::Running => {
                        status = Status::Running;
                        break;
                    }
                }
            }
            status
        }
        FALLBACK_FUNCTION_ID => {
            if child_tick_ids.is_empty() {
                Status::Success
            } else {
                let mut status = Status::Failure;
                for child in child_tick_ids {
                    match child.tick(caller)? {
                        Status::Success => {
                            status = Status::Success;
                            break;
                        }
                        Status::Failure => continue,
                        Status::Running => {
                            status = Status::Running;
                            break;
                        }
                    }
                }
                status
            }
        }
        PARALLEL_FUNCTION_ID => {
            // Ticks every child every time, then aggregates: Success only if
            // all children succeeded, Failure if any failed, else Running.
            let mut success = true;
            let mut failure = false;
            for child in child_tick_ids {
                match child.tick(caller)? {
                    Status::Success => continue,
                    Status::Failure => {
                        success = false;
                        failure = true;
                    }
                    Status::Running => {
                        success = false;
                    }
                }
            }
            if success {
                Status::Success
            } else if failure {
                Status::Failure
            } else {
                Status::Running
            }
        }
        RUN_CALL_FUNCTION_ID => {
            // A task-run call leaf: the full [`Call`] travels as one literal
            // parameter — introspectable data in the graph — and dispatches
            // straight through the caller, so any callable target runs (no
            // function-index entry required).
            let call_variable = get_node_parameter_variable(
                &NodeParameterId {
                    node: node.id,
                    parameter: RUN_CALL_PARAM_ID,
                },
                scope.node_parameters_variables,
            )?;
            let call: Call = arora_types::value_serde::from_value(call_variable.get_or_unit())
                .map_err(|e| BehaviorTreeError::InconsistentTreeError {
                    message: format!("run-call node {}: malformed call: {e}", node.id),
                })?;
            let result = caller
                .arora_call(call)
                .map_err(BehaviorTreeError::CallError)?;
            // A non-status return is a clean success: the call ran and produced
            // a value, and there is nothing to keep ticking for.
            result.ret.try_into().unwrap_or(Status::Success)
        }
        RUN_STATUS_FUNCTION_ID => {
            // The task-run status decorator: forwards its one child's status,
            // mirroring it onto the bound status output — a store key under the
            // Direct convention, where a run's observers watch it. Latches at
            // terminal: a finished run is inert (never re-invoked) until its
            // fragment is pruned. A child that errors ends the run `Failure`:
            // the status is written and latched, and the error goes up this
            // once, so it is reported and the run's siblings tick on from the
            // next tick.
            let latch = get_node_parameter_variable(
                &NodeParameterId {
                    node: node.id,
                    parameter: RUN_STATUS_LATCH_PARAM_ID,
                },
                scope.node_parameters_variables,
            )?;
            if let Ok(latched) = Status::try_from(latch.get_or_unit()) {
                if latched != Status::Running {
                    return Ok(Some(latched));
                }
            }
            let child =
                child_tick_ids
                    .first()
                    .ok_or_else(|| BehaviorTreeError::InconsistentTreeError {
                        message: format!("run-status decorator {} needs one child", node.id),
                    })?;
            let ticked = child.tick(caller);
            let out = get_node_parameter_variable(
                &NodeParameterId {
                    node: node.id,
                    parameter: RUN_STATUS_OUT_PARAM_ID,
                },
                scope.node_parameters_variables,
            )?;
            let status = match ticked {
                Ok(status) => status,
                Err(error) => {
                    out.set(Status::Failure.into());
                    latch.set(Status::Failure.into());
                    return Err(error);
                }
            };
            out.set(status.into());
            if status != Status::Running {
                latch.set(status.into());
            }
            status
        }
        RETRY_FUNCTION_ID => {
            // The failures so far persist in the node's own cell, or a key
            // bound to it; halting the node clears them (`halt`).
            let [child] = child_tick_ids else {
                return Err(BehaviorTreeError::InconsistentTreeError {
                    message: format!("retry {} needs exactly one child", node.id),
                });
            };
            let attempts_variable = get_node_parameter_variable(
                &NodeParameterId {
                    node: node.id,
                    parameter: RETRY_ATTEMPTS_PARAM_ID,
                },
                scope.node_parameters_variables,
            )?;
            let bound = if node.arguments.contains_key(&RETRY_NUM_ATTEMPTS_PARAM_ID) {
                attempts_bound(&argument(caller, RETRY_NUM_ATTEMPTS_PARAM_ID)?)
            } else {
                None
            };
            let attempts = match attempts_variable.get_or_unit() {
                Value::U32(attempts) => attempts,
                _ => 0,
            };
            // A bound of no attempt fails without ticking the child.
            if bound == Some(0) {
                attempts_variable.set(Value::U32(0));
                return Ok(Some(Status::Failure));
            }
            // The child, ticked afresh at the next tick after a failure:
            // having failed, it is not active, and the tick's end halts what
            // it left running.
            match child.tick(caller)? {
                Status::Success => {
                    attempts_variable.set(Value::U32(0));
                    Status::Success
                }
                Status::Running => Status::Running,
                Status::Failure => {
                    let attempts = attempts.saturating_add(1);
                    if bound.is_none_or(|bound| i64::from(attempts) < bound) {
                        attempts_variable.set(Value::U32(attempts));
                        Status::Running
                    } else {
                        attempts_variable.set(Value::U32(0));
                        Status::Failure
                    }
                }
            }
        }
        INVERTER_FUNCTION_ID => {
            let [child] = child_tick_ids else {
                return Err(BehaviorTreeError::InconsistentTreeError {
                    message: format!("inverter {} needs exactly one child", node.id),
                });
            };
            match child.tick(caller)? {
                Status::Success => Status::Failure,
                Status::Failure => Status::Success,
                Status::Running => Status::Running,
            }
        }
        IS_TRUE_FUNCTION_ID => match argument(caller, IS_TRUE_VALUE_PARAM_ID)? {
            Value::Boolean(true) => Status::Success,
            Value::Boolean(false) => Status::Failure,
            other => {
                return Err(BehaviorTreeError::InconsistentTreeError {
                    message: format!("is_true {}: {other:?} is not a bool", node.id),
                })
            }
        },
        FALLBACK_STAR_FUNCTION_ID => {
            // As `sequence_star`, the other way round: the index persists in
            // the node's parameter variable, so a Running child is resumed
            // past the children that already failed.
            let index_variable = get_node_parameter_variable(
                &NodeParameterId {
                    node: node.id,
                    parameter: FALLBACK_STAR_CURRENT_INDEX_PARAM_ID,
                },
                scope.node_parameters_variables,
            )?;
            let mut current_index = match index_variable.get_or_unit() {
                Value::U16(index) => index,
                _ => 0,
            };
            let mut status = Status::Failure;
            for child in child_tick_ids.iter().skip(current_index as usize) {
                match child.tick(caller)? {
                    Status::Failure => current_index += 1,
                    Status::Success => {
                        status = Status::Success;
                        break;
                    }
                    Status::Running => {
                        status = Status::Running;
                        break;
                    }
                }
            }
            if status != Status::Running {
                current_index = 0;
            }
            index_variable.set(Value::U16(current_index));
            status
        }
        TIMEOUT_FUNCTION_ID => {
            // The clock when the activation began persists in the node's own
            // cell, or a key bound to it; it is taken again at the first tick
            // of each activation, and cleared when the node finishes or is
            // halted (`halt`).
            let [child] = child_tick_ids else {
                return Err(BehaviorTreeError::InconsistentTreeError {
                    message: format!("timeout {} needs exactly one child", node.id),
                });
            };
            let started_variable = get_node_parameter_variable(
                &NodeParameterId {
                    node: node.id,
                    parameter: TIMEOUT_STARTED_PARAM_ID,
                },
                scope.node_parameters_variables,
            )?;
            let refuse = |what: String| BehaviorTreeError::InconsistentTreeError {
                message: format!("timeout {}: {what}", node.id),
            };
            let limit = argument(caller, TIMEOUT_SECONDS_PARAM_ID)?;
            let limit = seconds(&limit).ok_or_else(|| refuse(format!("seconds {limit:?}")))?;
            let now = argument(caller, TIMEOUT_T_PARAM_ID)?;
            let now_seconds =
                clock_seconds(&now).ok_or_else(|| refuse(format!("the clock t reads {now:?}")))?;
            let mut started = started_variable.get_or_unit();
            if first || clock_seconds(&started).is_none() {
                started = now.clone();
            }
            let elapsed = match (&now, &started) {
                // Nanoseconds subtract exactly, before they are made seconds.
                (Value::U64(now), Value::U64(started)) => now.saturating_sub(*started) as f64 / 1e9,
                _ => now_seconds - clock_seconds(&started).unwrap_or(now_seconds),
            };
            // The deadline is checked before the child is ticked: a child
            // not ticked this tick is halted as it ends.
            let status = if limit <= 0.0 || elapsed >= limit {
                Status::Failure
            } else {
                child.tick(caller)?
            };
            started_variable.set(if status == Status::Running {
                started
            } else {
                Value::Unit
            });
            status
        }
        SEQ_STAR_FUNCTION_ID => {
            // The current index persists in the node's parameter variable, so
            // a Running tree resumes past the children that already succeeded.
            let index_variable = get_node_parameter_variable(
                &NodeParameterId {
                    node: node.id,
                    parameter: SEQ_STAR_CURRENT_INDEX_PARAM_ID,
                },
                scope.node_parameters_variables,
            )?;
            let mut current_index = match index_variable.get_or_unit() {
                Value::U16(index) => index,
                _ => 0,
            };
            let mut status = Status::Success;
            for child in child_tick_ids.iter().skip(current_index as usize) {
                match child.tick(caller)? {
                    Status::Success => current_index += 1,
                    Status::Failure => {
                        status = Status::Failure;
                        break;
                    }
                    Status::Running => {
                        status = Status::Running;
                        break;
                    }
                }
            }
            if status != Status::Running {
                current_index = 0;
            }
            index_variable.set(Value::U16(current_index));
            status
        }
        // The core string nodes, value-based over their bound cells. A call is
        // computed into its argument's cell first, in the node's parameter
        // order, as for every other node. A selection an input reads is
        // computed too, and read from a cell of its own; a parameter the node
        // writes keeps the cell it writes to.
        function => {
            let writes = detached::native_writes(function);
            let mut selected = HashMap::new();
            for parameter in core_nodes::core_node_parameters(function).unwrap_or_default() {
                match node.arguments.get(&parameter.id) {
                    Some(Expression::Call(_)) => {
                        argument(caller, parameter.id)?;
                    }
                    Some(Expression::Select { .. }) if !writes.contains(&parameter.id) => {
                        let value = argument(caller, parameter.id)?;
                        selected.insert(parameter.id, VariableCell::local_with(value));
                    }
                    _ => {}
                }
            }
            return core_nodes::tick_core_node(function, node.id, |parameter| {
                if let Some(cell) = selected.get(&parameter) {
                    return Ok(cell.clone());
                }
                get_node_parameter_variable(
                    &NodeParameterId {
                        node: node.id,
                        parameter,
                    },
                    scope.node_parameters_variables,
                )
                .cloned()
            });
        }
    };
    Ok(Some(status))
}

#[allow(clippy::too_many_arguments)]
fn tick(
    caller: &mut dyn CallBridge,
    function: Option<&ModuleFunction>,
    calls: &FunctionIndex,
    argument_order: &[Uuid],
    plan: &[ArgPlan],
    variables: &RefCell<HashMap<Uuid, VariableCell>>,
    node_parameters_variables: &crate::id_hash::IdMap<NodeParameterId, VariableCell>,
    detached: (&Detached, Option<&[usize]>),
    outputs: Option<&Outputs>,
    child_tick_ids: &[TickId],
    direct: &[Child],
    node: &Node,
    record: &trace::TickRecord,
    activated: (Option<Uuid>, bool),
    trace: TraceTick,
) -> Result<Status, BehaviorTreeError> {
    let trace_line = |status: Status| {
        if trace != TraceTick::No {
            println!(
                "tick {} {} -> {:?}",
                node.id,
                node.display(Names::functions(calls)),
                status
            );
        }
    };
    // The detached nodes the node reads are brought up to date first.
    if let (detached, Some(pulls)) = detached {
        detached.pull(
            pulls,
            Scope {
                variables: &variables.borrow(),
                node_parameters_variables,
                calls,
            },
            caller,
        )?;
    }
    // The basic control nodes are wired in natively; everything else is
    // dispatched into a module through the engine.
    let builtin = tick_builtin(
        caller,
        Scope {
            variables: &variables.borrow(),
            node_parameters_variables,
            calls,
        },
        outputs,
        direct,
        node,
        activated.1,
        (argument_order, plan),
    )?;
    if let Some(status) = builtin {
        trace_line(status);
        return Ok(status);
    }

    let module_function =
        function.ok_or(BehaviorTreeError::CallError(CallError::FunctionNotFound {
            id: node.function,
        }))?;
    let function = &module_function.function;

    // the arguments by parameter id: lent to a dataflow node's call, boxed into a `Call` for any other
    let mut args: Vec<(Uuid, Value)> =
        Vec::with_capacity(node.arguments.len() + if node.children.is_some() { 2 } else { 1 });

    let nof_children = node
        .children
        .as_ref()
        .map(|children| children.len())
        .unwrap_or(0);
    assert_eq!(nof_children, child_tick_ids.len());

    if node.children.is_some() {
        // Check the presence of the `children` parameter, which must be the first one.
        let first_parameter_id = function.parameter_ordering.first().ok_or_else(|| {
            BehaviorTreeError::MissingChildrenParameter {
                node: node.id.to_owned(),
                function: node.function.to_owned(),
            }
        })?;
        let first_parameter = function.parameters.get(first_parameter_id).ok_or_else(|| {
            BehaviorTreeError::MissingChildrenParameter {
                node: node.id,
                function: node.function.to_owned(),
            }
        })?;
        if first_parameter.name != "children" {
            Err(BehaviorTreeError::MissingChildrenParameter {
                node: node.id,
                function: node.function.to_owned(),
            })?;
        }
        let first_parameter_type_id = first_parameter
            .ty
            .as_array()
            .ok_or_else(|| BehaviorTreeError::MissingChildrenParameter {
                node: node.id,
                function: node.function.to_owned(),
            })?
            .reference
            .id;
        if first_parameter_type_id != TickId::arora_type_id() {
            Err(BehaviorTreeError::MissingChildrenParameter {
                node: node.id,
                function: node.function.to_owned(),
            })?;
        }

        // Pass the tick ids of the children.
        args.push((
            *first_parameter_id,
            Value::array_of_type::<TickId>(
                child_tick_ids.iter().copied().map(Value::from).collect(),
            ),
        ))
    }

    // Resolving the remaining parameters, and passing them.
    // A local map of variables is maintained to update them when if mutated.
    // Some of them were setup to be shared, but it is transparent here.
    // They are indexed by parameter id.
    // a few parameters: a list, not a hash map (perf)
    let mut locals: Vec<(Uuid, VariableCell, bool)> = Vec::with_capacity(argument_order.len());
    // Arguments read through a selection: the function receives the selected
    // part. A selection is read-only — the interpreter refuses one on a
    // mutable parameter — so a mutation reported for it is not written back
    // over the whole source.
    let mut selected = Vec::new();
    {
        let variables = variables.borrow();
        let scope = Scope {
            variables: &variables,
            node_parameters_variables,
            calls,
        };
        for (param_id, plan) in argument_order.iter().zip(plan) {
            let value_expression = &plan.expression;
            let node_parameter = NodeParameterId {
                node: node.id.to_owned(),
                parameter: param_id.to_owned(),
            };
            let variable = match &plan.cell {
                Some(cell) => cell,
                None => get_node_parameter_variable(&node_parameter, node_parameters_variables)?,
            };

            // A call is computed into the argument's cell.
            if matches!(value_expression, Expression::Call(_)) {
                let value = compute_expression(scope, value_expression, caller, &node_parameter)?;
                variable.set_opt(Some(value).filter(|value| *value != Value::Unit));
            };

            if param_id == &_RET_PARAM_ID {
                locals.push((*param_id, variable.clone(), plan.optional));
                continue;
            }
            let value = if let Expression::Select { .. } = value_expression {
                selected.push(*param_id);
                // A selection over an absent value reads as absent (`Unit`).
                Some(compute_expression(
                    scope,
                    value_expression,
                    caller,
                    &node_parameter,
                )?)
                .filter(|value| *value != Value::Unit)
            } else {
                locals.push((*param_id, variable.clone(), plan.optional));
                variable.get()
            };
            args.push((*param_id, argument_value(value, plan.optional)));
        }
    }
    if let (Some(parameter), first) = activated {
        args.push((parameter, Value::Boolean(first)));
    }

    // The arguments as values: a bridge answering in process lends them to a
    // host function that takes them so, rather than boxing each one.
    let result = caller
        .arora_call_values(Some(module_function.module_id), node.function, args)
        .map_err(BehaviorTreeError::CallError)?;

    for mutated in result.mutated {
        if selected.contains(&mutated.id) {
            continue;
        }
        let (variable, optional) = locals
            .iter()
            .find(|(id, _, _)| *id == mutated.id)
            .map(|(_, cell, optional)| (cell, *optional))
            .ok_or_else(|| BehaviorTreeError::InternalError {
                message: format!(
                    "mutated parameter {} does not correspond to any local variable",
                    mutated.id
                ),
            })?;
        write_back(variable, *mutated.value, optional);
    }

    // If the node has a _ret argument (function does not return a status),
    // write the return value to the bound variable.
    let status = if let Some((_, var, _)) = locals.iter().find(|(id, _, _)| *id == _RET_PARAM_ID) {
        write_back(var, result.ret.clone(), function.return_ty.is_option());
        Status::Success
    } else {
        // A value no binding keeps: a trace watching the node reads it here.
        if record.is_on() && record.watches(node.id) {
            record.returned(node.id, &result.ret, function.return_ty.is_option());
        }
        result.ret.try_into().unwrap_or(Status::Success)
    };
    trace_line(status);
    Ok(status)
}

/// The parameter of `function` the interpreter fills with whether a tick is
/// the first of the node's activation: one named `activated`, a `bool`
/// passed by value, that `node` leaves unbound.
fn activated_parameter(node: &Node, function: &Function) -> Option<Uuid> {
    function
        .parameter_ordering
        .iter()
        .find(|id| {
            function.parameters.get(id).is_some_and(|parameter| {
                parameter.name == ACTIVATED_PARAM_NAME
                    && !parameter.mutable
                    && parameter.ty == FrozenTy::from(PrimitiveKind::Boolean)
            })
        })
        .filter(|id| !node.arguments.contains_key(id))
        .copied()
}

/// The name of a module function's parameter the interpreter fills with
/// whether a tick is the first of the node's activation
/// ([`activity`](crate::activity)): a function declaring `activated: bool`
/// drops what it holds for the last activation when it is `true`.
pub const ACTIVATED_PARAM_NAME: &str = "activated";

/// Whether `function` declares its parameter `parameter` as an optional.
pub(crate) fn is_optional(function: &Function, parameter: &Uuid) -> bool {
    function
        .parameters
        .get(parameter)
        .is_some_and(|parameter| parameter.ty.is_option())
}

/// The argument a bound value passes to a module function. To an optional
/// parameter, an absent value — a store key that is not set (yet), or a
/// selection over one — passes `None`, so the function decides what an absent
/// value means, and a value passes framed as `Some(value)` (unless it already
/// is an optional). To any other parameter, an absent value passes `()`, which
/// the function refuses unless it takes it.
pub(crate) fn argument_value(value: Option<Value>, optional: bool) -> Value {
    match (value, optional) {
        (Some(value @ Value::Option(_)), _) => value,
        (Some(value), true) => Value::Option(Some(Box::new(value))),
        (Some(value), false) => value,
        (None, true) => Value::Option(None),
        (None, false) => Value::Unit,
    }
}

/// Write a mutated parameter, or a bound return, back to its cell. An optional maps
/// onto the cell's presence: `Some(v)` writes `v` (creating the store key if
/// it did not exist), `None` unsets the cell — and leaves an already-unset one
/// untouched. Any other value is written as is.
pub(crate) fn write_back(variable: &VariableCell, value: Value, optional: bool) {
    match value {
        Value::Option(Some(value)) if optional => variable.set(*value),
        Value::Option(None) if optional => {
            if variable.get().is_some() {
                variable.set_opt(None);
            }
        }
        value => variable.set(value),
    }
}

/// A retry's bound on its attempts, read from its `num_attempts`: any
/// integer, or a string of one (Groot's form); a negative one, or anything
/// else, is no bound.
/// A timeout's limit in seconds: a number of any width, or its text, as a
/// Groot attribute holds it.
fn seconds(value: &Value) -> Option<f64> {
    match value {
        Value::String(text) => text.trim().parse().ok(),
        value => number(value),
    }
}

/// A clock reading in seconds: an unsigned integer in nanoseconds
/// (`arora/time`), or a float in seconds. `None` for anything else, `()`
/// included.
fn clock_seconds(value: &Value) -> Option<f64> {
    match value {
        Value::U64(ns) => Some(*ns as f64 / 1e9),
        Value::U32(ns) => Some(f64::from(*ns) / 1e9),
        Value::F64(s) => Some(*s),
        Value::F32(s) => Some(f64::from(*s)),
        _ => None,
    }
}

/// A number of any width as an `f64`.
fn number(value: &Value) -> Option<f64> {
    Some(match value {
        Value::F64(n) => *n,
        Value::F32(n) => f64::from(*n),
        Value::I8(n) => f64::from(*n),
        Value::I16(n) => f64::from(*n),
        Value::I32(n) => f64::from(*n),
        Value::I64(n) => *n as f64,
        Value::U8(n) => f64::from(*n),
        Value::U16(n) => f64::from(*n),
        Value::U32(n) => f64::from(*n),
        Value::U64(n) => *n as f64,
        _ => return None,
    })
}

fn attempts_bound(value: &Value) -> Option<i64> {
    let bound = match value {
        Value::I8(n) => i64::from(*n),
        Value::I16(n) => i64::from(*n),
        Value::I32(n) => i64::from(*n),
        Value::I64(n) => *n,
        Value::U8(n) => i64::from(*n),
        Value::U16(n) => i64::from(*n),
        Value::U32(n) => i64::from(*n),
        Value::U64(n) => i64::try_from(*n).unwrap_or(i64::MAX),
        Value::String(text) => text.trim().parse().ok()?,
        _ => return None,
    };
    (bound >= 0).then_some(bound)
}

/// Specialization of Callable that returns a Status.
trait Tickable {
    fn tick(&self, caller: &mut dyn CallBridge) -> Result<Status, BehaviorTreeError>;
}

impl Tickable for TickId {
    fn tick(&self, caller: &mut dyn CallBridge) -> Result<Status, BehaviorTreeError> {
        CallableId {
            id: self.callable_id,
        }
        .tick(caller)
    }
}

impl Tickable for CallableId {
    fn tick(&self, caller: &mut dyn CallBridge) -> Result<Status, BehaviorTreeError> {
        let value = self.call(caller).map_err(BehaviorTreeError::CallError)?;
        value.try_into().map_err(|_| {
            BehaviorTreeError::ConversionError(ConversionError {
                message: "return value cannot be interpreted as a Status".to_string(),
            })
        })
    }
}

/// The usual Tickable object in behavior trees, which is also Callable.
/// A parameter of a node, resolved when the tree is lowered.
struct ArgPlan {
    expression: Expression,
    cell: Option<VariableCell>,
    optional: bool,
}

struct TickFunction {
    node: Rc<Node>,
    /// The module function the node calls, resolved against the device's
    /// index when the tree was lowered; `None` for a function the index did
    /// not have (or a native node, which needs none).
    function: Option<ModuleFunction>,
    /// The functions the node's call expressions state, resolved against the
    /// same index, with the node's own function: what a call frames its
    /// arguments by, and what a trace names.
    calls: Rc<FunctionIndex>,
    /// The node's parameters in the order its arguments are evaluated: its
    /// function's parameter order, then any others by id. A call in one
    /// argument runs before a call in the next, every tick.
    argument_order: Rc<[Uuid]>,
    /// For each parameter of `argument_order`: its argument, its cell and whether it is optional, resolved once
    /// (perf: no hash lookups per tick)
    plan: Rc<[ArgPlan]>,
    locals: Rc<RefCell<HashMap<Uuid, VariableCell>>>,
    node_arg_variables: Rc<crate::id_hash::IdMap<NodeParameterId, VariableCell>>,
    detached: Rc<Detached>,
    /// The detached nodes the node reads, brought up to date before it ticks.
    pulls: Option<Rc<[usize]>>,
    /// Where the node writes, for an `Unpack` or a `Scatter` node.
    outputs: Option<Outputs>,
    children: Vec<TickId>,
    /// The same children, ticked directly
    direct: Vec<Child>,
    /// Where the node records the status it returns, while a trace runs.
    record: Rc<trace::TickRecord>,
    /// The module function's `activated` parameter, which the node leaves
    /// unbound: told whether this tick is the first of an activation.
    activated: Option<Uuid>,
    /// Where the node records the status it returns, every tick.
    activity: Rc<activity::Activity>,
    trace: TraceTick,
}

impl Tickable for TickFunction {
    fn tick(&self, caller: &mut dyn CallBridge) -> Result<Status, BehaviorTreeError> {
        let ticked = tick(
            caller,
            self.function.as_ref(),
            &self.calls,
            &self.argument_order,
            &self.plan,
            &self.locals,
            &self.node_arg_variables,
            (&self.detached, self.pulls.as_deref()),
            self.outputs.as_ref(),
            &self.children,
            &self.direct,
            &self.node,
            &self.record,
            (self.activated, !self.activity.was_active(self.node.id)),
            self.trace,
        );
        let status = *ticked.as_ref().unwrap_or(&Status::Failure);
        self.activity.ticked(self.node.id, status);
        if self.record.is_on() {
            self.record.status(self.node.id, status);
        }
        ticked
    }
}

impl Callable for TickFunction {
    fn call(&self, caller: &mut dyn CallBridge) -> Result<Value, CallError> {
        self.tick(caller)
            .map(Into::<Value>::into)
            .map_err(Into::<CallError>::into)
    }
}

// Loading behavior trees.
//====================================================================
pub fn load_behavior_tree_nodes(nodes: Vec<Node>) -> Result<BehaviorTree, BehaviorTreeError> {
    // The bare schema (YAML) path has no variable names to resolve against a
    // store, so every cell stays tree-local.
    load_behavior_tree_nodes_with(nodes, &|_| None, &HashMap::new())
}

/// Like [`load_behavior_tree_nodes`], but binds each `{var}` whose name
/// `resolver` resolves to a data-store slot (the Direct convention — variable
/// name == store key). `names` maps each variable id to the name the resolver
/// expects; ids absent from it (or that the resolver declines) stay tree-local.
/// This is the path the shared-graph lowering
/// ([`build_behavior_tree`](crate::graph::build_behavior_tree)) uses.
///
/// The first node is the root. A call to a module function that the tree does
/// not hold, being neither the root nor a child of a held node, is detached
/// ([`detached`]): it runs when what it outputs is read.
pub fn load_behavior_tree_nodes_with(
    nodes: Vec<Node>,
    resolver: &VariableResolver,
    names: &HashMap<Uuid, String>,
) -> Result<BehaviorTree, BehaviorTreeError> {
    let mut node_index: HashMap<Uuid, Rc<Node>> = HashMap::new();
    let mut listed: Vec<Rc<Node>> = Vec::new();
    let mut root: Option<Rc<Node>> = None;
    let mut variables = HashMap::new();
    let mut node_parameters_variables = crate::id_hash::IdMap::default();
    let mut arguments = Vec::new();
    let mut outputs = HashMap::new();
    for mut node in nodes {
        node.arguments = node
            .arguments
            .into_iter()
            .map(|(parameter, argument)| (parameter, with_call_site_cells(argument)))
            .collect();
        let shared_node = Rc::new(node);
        if root.is_none() {
            // first node is the root?
            root = Some(shared_node.clone());
        }
        listed.push(shared_node.clone());

        // Index the node and check for duplicates.
        let existing_node = node_index.insert(shared_node.id, shared_node.clone());
        if let Some(existing_node) = existing_node {
            return Err(BehaviorTreeError::InconsistentTreeError {
                message: format!("duplicate node {}", existing_node.id),
            });
        }

        for (param_id, arg_expr) in &shared_node.arguments {
            arguments.push((
                NodeParameterId {
                    node: shared_node.id.to_owned(),
                    parameter: param_id.to_owned(),
                },
                arg_expr.clone(),
            ));
        }
    }

    // The nodes the tree holds: the root, and the children of a held node.
    // A call no node holds is detached (see [`detached`]), and its return
    // value is a port whether or not `_ret` is bound.
    let mut attached = HashSet::new();
    let mut held: Vec<Uuid> = root.iter().map(|root| root.id).collect();
    while let Some(id) = held.pop() {
        if attached.insert(id) {
            if let Some(children) = node_index.get(&id).and_then(|node| node.children.as_ref()) {
                held.extend(children.iter().copied());
            }
        }
    }
    let detached_nodes = Detached::select(&listed, &attached);
    let detached_ids: HashSet<Uuid> = detached_nodes.iter().map(|node| node.id).collect();
    let mut bindings = crate::id_hash::IdMap::default();
    let mut fed_inputs = HashSet::new();
    for node in &detached_nodes {
        if !node.arguments.contains_key(&_RET_PARAM_ID) {
            node_parameters_variables.insert(
                NodeParameterId {
                    node: node.id,
                    parameter: _RET_PARAM_ID,
                },
                VariableCell::local(),
            );
        }
    }

    // Setup variables for every parameter. An argument that reads another
    // node's argument shares its cell, so it is set up once that one is: the
    // pending arguments are swept until none is left, and a sweep that sets up
    // none reports what it could not resolve.
    let mut pending = arguments;
    while !pending.is_empty() {
        let before = pending.len();
        let mut unresolved = Vec::new();
        for (node_param, arg_expr) in pending {
            if read_argument(&arg_expr)
                .is_some_and(|source| !node_parameters_variables.contains_key(source))
            {
                unresolved.push((node_param, arg_expr));
                continue;
            }
            let cell = setup_node_parameter_variable(
                &node_param,
                &arg_expr,
                &mut variables,
                &mut node_parameters_variables,
                resolver,
                names,
            )?;
            // A detached node's port bound to a store key keeps a tree-local
            // cell of its own, which `@node._ret` reads; the key is published to
            // after the tree ticks. A return bound to another node's input
            // feeds the input its chain of ports ends at: when that input
            // names a store key, the two share a tree-local cell, every port
            // on the chain follows once the aliases do, and the key is not
            // written. A detached input on the chain may already have a cell
            // of its own, so the end of the chain decides.
            let detached = detached_ids.contains(&node_param.node);
            let fed = read_argument(&arg_expr)
                .filter(|_| detached && node_param.parameter == _RET_PARAM_ID)
                .map(|input| {
                    let mut fed = input.clone();
                    for _ in 0..node_index.len() {
                        let next = node_index
                            .get(&fed.node)
                            .and_then(|node| node.arguments.get(&fed.parameter))
                            .and_then(read_argument);
                        match next {
                            Some(next) => fed = next.clone(),
                            None => break,
                        }
                    }
                    fed
                })
                .filter(|fed| {
                    matches!(
                        node_parameters_variables.get(fed),
                        Some(VariableCell::Stored(_))
                    )
                });
            if let Some(fed) = fed {
                let port = VariableCell::local();
                node_parameters_variables.insert(node_param.clone(), port.clone());
                node_parameters_variables.insert(fed.clone(), port);
                fed_inputs.insert(fed);
            } else if matches!(cell, VariableCell::Stored(_)) && detached {
                node_parameters_variables.insert(node_param.clone(), VariableCell::local());
                bindings.insert(node_param, cell);
            }
        }
        if let Some((node_param, arg_expr)) =
            unresolved.first().filter(|_| unresolved.len() == before)
        {
            setup_node_parameter_variable(
                node_param,
                arg_expr,
                &mut variables,
                &mut node_parameters_variables,
                resolver,
                names,
            )?;
        }
        pending = unresolved;
    }

    // An argument that reads a fed input, at any remove, shares the cell it
    // now has, wherever the sweep set it up: the cell of the last fed input of
    // its chain, which no fed input aliases, so the result does not depend on
    // the order the arguments are visited in.
    if !fed_inputs.is_empty() {
        let sources: HashMap<NodeParameterId, NodeParameterId> = node_index
            .values()
            .flat_map(|node| {
                node.arguments.iter().filter_map(|(parameter, argument)| {
                    read_argument(argument).map(|source| {
                        (
                            NodeParameterId {
                                node: node.id,
                                parameter: *parameter,
                            },
                            source.clone(),
                        )
                    })
                })
            })
            .collect();
        for reader in sources.keys() {
            let mut at = reader;
            let mut fed = None;
            for _ in 0..sources.len() {
                let Some(source) = sources.get(at) else {
                    break;
                };
                if fed_inputs.contains(source) {
                    fed = Some(source);
                }
                at = source;
            }
            if let Some(cell) = fed.and_then(|fed| node_parameters_variables.get(fed).cloned()) {
                node_parameters_variables.insert(reader.clone(), cell);
            }
        }
    }

    // The data nodes, once every argument has its cell.
    for node in node_index.values() {
        if let Some(bound) = bind_data_node(node, names, &node_parameters_variables)? {
            outputs.insert(node.id, bound);
        }
    }
    let record = Rc::new(trace::TickRecord::default());
    let detached = Detached::new(detached_nodes, bindings, record.clone());

    Ok(BehaviorTree {
        root: root.ok_or_else(|| BehaviorTreeError::InconsistentTreeError {
            message: "behavior tree has no nodes".to_string(),
        })?,
        node_index,
        variables: Rc::new(RefCell::new(variables)),
        node_arg_variables: Rc::new(node_parameters_variables),
        outputs,
        detached: Rc::new(detached),
        variable_names: names.clone(),
        record,
        activity: Rc::default(),
    })
}

pub fn load_behavior_tree_yaml(yaml: &str) -> Result<BehaviorTree, BehaviorTreeError> {
    load_behavior_tree_nodes(yaml_serde::from_str(yaml)?)
}

/// Load a tree from its [text], its functions found in `functions`,
/// binding each variable `resolver` resolves to a store slot, as
/// [`build_behavior_tree`](graph::build_behavior_tree) does. A text with an
/// error is refused with every error, each at its `line:column`; warnings do
/// not stop it. A column counts characters.
pub fn load_behavior_tree_text(
    source: &str,
    functions: &FunctionIndex,
    resolver: &VariableResolver,
) -> Result<BehaviorTree, BehaviorTreeError> {
    graph::build_behavior_tree(&text::load(source, functions)?, resolver)
}

// Other helpers
//=======================================================
fn get_variable<'a>(
    variables: &'a HashMap<Uuid, VariableCell>,
    variable_id: &Uuid,
    node_id: &Uuid,
) -> Result<&'a VariableCell, BehaviorTreeError> {
    variables
        .get(variable_id)
        .ok_or_else(|| BehaviorTreeError::VariableNotFound {
            variable: variable_id.to_owned(),
            node: node_id.to_owned(),
        })
}

/// Check a data node's arguments, and bind where an `Unpack` or a `Scatter`
/// node writes: `None` for any other node.
///
/// `Equal` needs both its arguments, `Unpack` its values and `Scatter` its
/// values and keys, linked. Each of `Unpack`'s other arguments is an output
/// port bound to a variable, whose cell the generic lowering already set up;
/// two ports may not bind one variable, by id or by name. `Scatter`'s
/// `within`, if linked, is a literal key prefix, the tree's whole namespace
/// when empty (see [`scatter::Scatter::bind`]).
pub(crate) fn bind_data_node(
    node: &Node,
    names: &HashMap<Uuid, String>,
    node_parameters_variables: &crate::id_hash::IdMap<NodeParameterId, VariableCell>,
) -> Result<Option<Outputs>, BehaviorTreeError> {
    let refuse = |what: String| {
        Err(BehaviorTreeError::InconsistentTreeError {
            message: format!("node {}: {what}", node.id),
        })
    };
    let required: &[Uuid] = match node.function {
        EQUAL_FUNCTION_ID => &[EQUAL_A_PARAM_ID, EQUAL_B_PARAM_ID],
        IS_TRUE_FUNCTION_ID => &[IS_TRUE_VALUE_PARAM_ID],
        TIMEOUT_FUNCTION_ID => &[TIMEOUT_SECONDS_PARAM_ID, TIMEOUT_T_PARAM_ID],
        UNPACK_FUNCTION_ID => &[UNPACK_VALUES_PARAM_ID],
        SCATTER_FUNCTION_ID => &[SCATTER_VALUES_PARAM_ID, SCATTER_KEYS_PARAM_ID],
        _ => return Ok(None),
    };
    if let Some(missing) = required.iter().find(|id| !node.arguments.contains_key(id)) {
        return refuse(format!("argument {missing} is not linked"));
    }
    if node.function == SCATTER_FUNCTION_ID {
        return Ok(Some(Outputs::Keys(Rc::new(scatter::Scatter::bind(node)?))));
    }
    if node.function != UNPACK_FUNCTION_ID {
        return Ok(None);
    }
    let mut bound = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (param, expression) in &node.arguments {
        if *param == UNPACK_VALUES_PARAM_ID {
            continue;
        }
        let Some(index) = crate::nodes::unpack_out_index(*param) else {
            return refuse(format!("Unpack has no port {param}"));
        };
        let Expression::VariableId(variable) = expression else {
            return refuse(format!(
                "Unpack's out_{index} is written, so it binds a variable, not {expression:?}"
            ));
        };
        let target = names
            .get(variable)
            .map_or_else(|| variable.to_string(), |name| format!("'{name}'"));
        if !seen.insert(target.clone()) {
            return refuse(format!("two of Unpack's ports write the variable {target}"));
        }
        bound.push(index);
    }
    let count = bound.iter().max().map_or(0, |last| last + 1);
    let mut outputs = vec![None; count];
    for index in bound {
        let port = NodeParameterId {
            node: node.id,
            parameter: UNPACK_OUT_PARAM_IDS[index],
        };
        outputs[index] =
            Some(get_node_parameter_variable(&port, node_parameters_variables)?.clone());
    }
    Ok(Some(Outputs::Ports(outputs.into())))
}

/// The other node's argument `expression` reads, through any selection.
fn read_argument(expression: &Expression) -> Option<&NodeParameterId> {
    match expression {
        Expression::NodeArgument(source) => Some(source),
        Expression::Select { source, .. } => read_argument(source),
        _ => None,
    }
}

fn get_node_parameter_variable<'a>(
    node_parameter: &NodeParameterId,
    node_parameters_variables: &'a crate::id_hash::IdMap<NodeParameterId, VariableCell>,
) -> Result<&'a VariableCell, BehaviorTreeError> {
    node_parameters_variables
        .get(node_parameter)
        .ok_or_else(|| BehaviorTreeError::InconsistentTreeError {
            message: format!("node parameter {} was not found", node_parameter),
        })
}

/// Sets up a variable for the given node parameter.
/// A variable will always be added to the `node_parameters_variables`.
/// If the parameter refers to a variable that does not exist yet,
/// it will be created with the default value `Value::Unit`.
/// If a parameter has to be computed with a function call,
/// the variable will hold the default value `Value::Unit`.
pub(crate) fn setup_node_parameter_variable(
    node_parameter: &NodeParameterId,
    argument_expression: &Expression,
    variables: &mut HashMap<Uuid, VariableCell>,
    node_parameters_variables: &mut crate::id_hash::IdMap<NodeParameterId, VariableCell>,
    resolver: &VariableResolver,
    names: &HashMap<Uuid, String>,
) -> Result<VariableCell, BehaviorTreeError> {
    let variable = match argument_expression {
        Expression::Value(value) => VariableCell::local_with(value.to_owned()),
        Expression::Uuid(uuid) => {
            let value = Value::ArrayU8(uuid.as_bytes().to_vec());
            VariableCell::local_with(value)
        }
        Expression::Variable(variable) => variable.clone(),
        Expression::VariableId(variable_id) => {
            variable_cell(*variable_id, variables, resolver, names)
        }
        Expression::NodeArgument(other_node_parameter) => node_parameters_variables
            .get(other_node_parameter)
            .ok_or_else(|| BehaviorTreeError::InconsistentTreeError {
                message: format!(
                    "node argument {} used by node argument {} was not found",
                    other_node_parameter,
                    node_parameter.to_owned()
                ),
            })?
            .to_owned(),
        // A selection shares its source's cell; the `Key` path is applied on
        // read (see `compute_expression`), not at bind time.
        Expression::Select { source, .. } => setup_node_parameter_variable(
            node_parameter,
            source,
            variables,
            node_parameters_variables,
            resolver,
            names,
        )?,
        Expression::Call(_) => {
            // The variables the call reads, at any depth, get their cells now:
            // a call reads them when the node ticks.
            bind_variables(argument_expression, variables, resolver, names);
            VariableCell::local()
        }
    };
    node_parameters_variables.insert(node_parameter.to_owned(), variable.to_owned());
    Ok(variable)
}

/// Give every variable `expression` reads, at any depth, its cell.
pub(crate) fn bind_variables(
    expression: &Expression,
    variables: &mut HashMap<Uuid, VariableCell>,
    resolver: &VariableResolver,
    names: &HashMap<Uuid, String>,
) {
    match expression {
        Expression::VariableId(id) => {
            variable_cell(*id, variables, resolver, names);
        }
        Expression::Select { source, .. } => bind_variables(source, variables, resolver, names),
        Expression::Call(call) => {
            let parts = [&call.module, &call.function].into_iter().chain(
                call.arguments
                    .iter()
                    .flat_map(|(parameter, argument)| [parameter, argument]),
            );
            for part in parts {
                bind_variables(part, variables, resolver, names);
            }
        }
        _ => {}
    }
}

/// The cell of the variable `variable_id`, created at its first reference:
/// bound to the host data store if the resolver knows its name (the Direct
/// convention — variable name == store key), otherwise tree-local. A
/// tree-local name never reaches the resolver. The cell is keyed by its own
/// id, so every reference to the same `{var}` shares it (see the
/// `shared_variable_id_resolves_to_one_cell` regression test).
pub(crate) fn variable_cell(
    variable_id: Uuid,
    variables: &mut HashMap<Uuid, VariableCell>,
    resolver: &VariableResolver,
    names: &HashMap<Uuid, String>,
) -> VariableCell {
    variables
        .entry(variable_id)
        .or_insert_with(|| {
            names
                .get(&variable_id)
                .filter(|name| !is_tree_local(name))
                .and_then(|name| resolver(name))
                .map(VariableCell::stored)
                .unwrap_or_else(VariableCell::local)
        })
        .clone()
}

/// What an expression is evaluated against: the tree's variables, the cells
/// of the nodes' arguments, and the signatures of the functions its calls
/// state.
#[derive(Clone, Copy)]
pub(crate) struct Scope<'a> {
    pub(crate) variables: &'a HashMap<Uuid, VariableCell>,
    pub(crate) node_parameters_variables: &'a crate::id_hash::IdMap<NodeParameterId, VariableCell>,
    pub(crate) calls: &'a FunctionIndex,
}

pub(crate) fn compute_expression(
    scope: Scope,
    expression: &Expression,
    caller: &mut dyn CallBridge,
    node_parameter: &NodeParameterId,
) -> Result<Value, BehaviorTreeError> {
    let value = match expression {
        Expression::Value(value) => value.to_owned(),
        Expression::Uuid(uuid) => Value::ArrayU8(uuid.as_bytes().to_vec()),
        Expression::Variable(variable) => variable.get_or_unit(),
        Expression::VariableId(variable_id) => {
            let variable = get_variable(scope.variables, variable_id, &node_parameter.node)?;
            variable.get_or_unit()
        }
        Expression::Call(call) => call_expression(scope, call, caller, node_parameter)?,
        Expression::NodeArgument(other_node_parameter) => {
            let variable =
                get_node_parameter_variable(other_node_parameter, scope.node_parameters_variables)?;
            variable.get_or_unit()
        }
        Expression::Select { source, path } => {
            let value = compute_expression(scope, source, caller, node_parameter)?;
            select(path, &value)?
        }
    };
    Ok(value)
}

/// Read `path` out of `value`. A selection over an absent value reads as
/// absent (`Unit`), as the absent value itself does; a path the present value
/// does not have is an error.
fn select(path: &arora_types::data::Key, value: &Value) -> Result<Value, BehaviorTreeError> {
    if *value == Value::Unit {
        return Ok(Value::Unit);
    }
    path.select(value)
        .map_err(|message| BehaviorTreeError::InconsistentTreeError { message })
}

fn compute_uuid(
    scope: Scope,
    expression: &Expression,
    caller: &mut dyn CallBridge,
    node_parameter: &NodeParameterId,
) -> Result<Uuid, BehaviorTreeError> {
    match expression {
        Expression::Uuid(uuid) => Ok(uuid.to_owned()),
        Expression::VariableId(variable_id) => {
            let variable = get_variable(scope.variables, variable_id, &node_parameter.node)?;
            try_into_uuid(&variable.get_or_unit(), &Some(variable_id))
        }
        expression => try_into_uuid(
            &compute_expression(scope, expression, caller, node_parameter)?,
            &None,
        ),
    }
}

fn try_into_uuid(value: &Value, variable_id: &Option<&Uuid>) -> Result<Uuid, BehaviorTreeError> {
    if let Value::ArrayU8(uuid_bytes) = value {
        let uuid = Uuid::from_slice(uuid_bytes.as_slice()).map_err(|e| {
            BehaviorTreeError::ConversionError(ConversionError {
                message: format!(
                    "bytes of variable {:?} are not an uuid ({})",
                    variable_id, e
                ),
            })
        })?;
        Ok(uuid)
    } else {
        Err(BehaviorTreeError::ConversionError(ConversionError {
            message: format!("variable {:?} is not an uuid", variable_id),
        }))
    }
}

/// The cell a mutated parameter of a call is written back to: the variable,
/// anonymous cell or node argument its argument reads. A literal argument is
/// an anonymous cell once the tree is built ([`with_call_site_cells`]). A
/// selection or a computed value has no cell of its own.
pub(crate) fn written_cell(scope: Scope, argument: &Expression) -> Option<VariableCell> {
    match argument {
        Expression::Variable(cell) => Some(cell.clone()),
        Expression::VariableId(id) => scope.variables.get(id).cloned(),
        Expression::NodeArgument(at) => scope.node_parameters_variables.get(at).cloned(),
        _ => None,
    }
}

/// Evaluate a call expression: its module, function and arguments first,
/// innermost call first, then the call itself.
///
/// When the function is one the tree was lowered with ([`Scope::calls`]), an
/// argument is framed as the parameter's type asks: an absent value passes
/// `None` to an optional parameter. A parameter the function reports mutated
/// is written back to the cell its argument reads, which keeps a stateful
/// function's state from one tick to the next.
fn call_expression(
    scope: Scope,
    call: &CallExpression,
    caller: &mut dyn CallBridge,
    node_parameter: &NodeParameterId,
) -> Result<Value, BehaviorTreeError> {
    let module_id = compute_uuid(scope, &call.module, caller, node_parameter)?;
    let function_id = compute_uuid(scope, &call.function, caller, node_parameter)?;
    if is_interpreter_function_id(function_id) {
        // A tree runs inside the interpreter's tick: it cannot call the
        // interpreter back.
        return Err(BehaviorTreeError::InconsistentTreeError {
            message: format!(
                "{node_parameter}: {} calls the interpreter module's function {function_id}, \
                 which a tree does not call",
                Expression::Call(Box::new(call.clone())).display(Names::functions(scope.calls))
            ),
        });
    }
    let function = scope.calls.get(&function_id).map(|f| &f.function);
    let mut args = Vec::with_capacity(call.arguments.len());
    let mut written = Vec::new();
    let mut unwritable = Vec::new();
    for (arg_id_expression, value_expression) in &call.arguments {
        let arg_id = compute_uuid(scope, arg_id_expression, caller, node_parameter)?;
        let value = compute_expression(scope, value_expression, caller, node_parameter)?;
        let optional = function.is_some_and(|function| is_optional(function, &arg_id));
        match written_cell(scope, value_expression) {
            Some(cell) => written.push((arg_id, cell, optional)),
            None => unwritable.push(arg_id),
        }
        args.push((
            arg_id,
            argument_value(Some(value).filter(|value| *value != Value::Unit), optional),
        ));
    }
    // lent to a host function that answers so (a dataflow node), boxed into a `Call` otherwise (perf)
    let result = caller
        .arora_call_values(Some(module_id), function_id, args)
        .map_err(BehaviorTreeError::CallError)?;
    // Lowering refuses a mutable parameter fed by a selection or a call when
    // the call states its parameter; one it computes is checked here, when
    // the function writes it back.
    for mutated in result.mutated {
        if let Some((_, cell, optional)) = written.iter().find(|(id, ..)| *id == mutated.id) {
            write_back(cell, *mutated.value, *optional);
        } else if unwritable.contains(&mutated.id) {
            return Err(BehaviorTreeError::InconsistentTreeError {
                message: format!(
                    "{node_parameter}: {} writes back parameter {}, whose argument, a selection \
                     or a call, has no cell to hold it",
                    Expression::Call(Box::new(call.clone())).display(Names::functions(scope.calls)),
                    mutated.id
                ),
            });
        }
    }
    Ok(result.ret)
}

/// Whether `function` is one of the interpreter module's own functions
/// (`load`, `edit`, `spawn`, `spawn_graph`, `trace`, `halt`). They act on the
/// interpreter, which a tree cannot call while it is being ticked, so a tree
/// names none of them.
pub(crate) fn is_interpreter_function(function: &ModuleFunction) -> bool {
    function.module_id == arora_behavior::interpreter_module::ID
        && is_interpreter_function_id(function.function_id)
}

/// Whether `function` is the id of one of the interpreter module's own
/// functions; see [`is_interpreter_function`].
pub(crate) fn is_interpreter_function_id(function: Uuid) -> bool {
    use arora_behavior::interpreter_module::{EDIT, HALT, LOAD, READ, SPAWN, SPAWN_GRAPH, TRACE};
    [LOAD, EDIT, READ, SPAWN, SPAWN_GRAPH, TRACE, HALT].contains(&function)
}

// Call expressions.
//=======================================================
/// Every call expression in `expression`, the nested ones included, outermost
/// first.
fn calls_in<'e>(expression: &'e Expression, found: &mut Vec<&'e CallExpression>) {
    match expression {
        Expression::Call(call) => {
            found.push(call);
            calls_in(&call.module, found);
            calls_in(&call.function, found);
            for (parameter, argument) in &call.arguments {
                calls_in(parameter, found);
                calls_in(argument, found);
            }
        }
        Expression::Select { source, .. } => calls_in(source, found),
        _ => {}
    }
}

/// The signatures of the functions `node`'s call expressions state, and of
/// the node's own function, from `functions`: what a call frames its arguments
/// by and a trace names. A call whose function is computed, or not in
/// `functions`, is framed as it is given and fails when it ticks if the
/// function does not exist, as a module leaf does.
///
/// Refuses, naming the call:
/// - a call to the interpreter module's functions, which a tree does not call;
/// - an argument for a parameter the function does not have;
/// - a mutable parameter fed by a selection or a call: the function writes it
///   back, and neither has a cell to hold what it writes. A literal
///   holds it at the call site, a variable or a node argument in its cell.
fn call_signatures(
    node: &Node,
    functions: &FunctionIndex,
) -> Result<FunctionIndex, BehaviorTreeError> {
    let mut signatures = expression_call_signatures(
        || format!("node {}", node.id),
        node.arguments.values(),
        functions,
    )?;
    if let Some(function) = functions.get(&node.function) {
        signatures.insert(node.function, function.clone());
    }
    Ok(signatures)
}

/// The signatures of the functions the calls in `arguments` state, checked as
/// [`call_signatures`] says; `owner` names what holds them in a refusal.
pub(crate) fn expression_call_signatures<'e>(
    owner: impl Fn() -> String,
    arguments: impl IntoIterator<Item = &'e Expression>,
    functions: &FunctionIndex,
) -> Result<FunctionIndex, BehaviorTreeError> {
    let mut signatures = FunctionIndex::new();
    let mut calls = Vec::new();
    for argument in arguments {
        calls_in(argument, &mut calls);
    }
    if calls.is_empty() {
        return Ok(signatures);
    }
    let names = Names::functions(functions);
    let refuse = |call: &CallExpression, why: String| {
        Err(BehaviorTreeError::InconsistentTreeError {
            message: format!(
                "{}: {} {why}",
                owner(),
                Expression::Call(Box::new(call.clone())).display(names)
            ),
        })
    };
    for call in calls {
        let Some(function_id) = stated_id(&call.function) else {
            continue;
        };
        if is_interpreter_function_id(function_id) {
            return refuse(
                call,
                "calls the interpreter module, which a tree does not call".to_string(),
            );
        }
        let Some(signature) = functions.get(&function_id) else {
            continue;
        };
        for (parameter, argument) in &call.arguments {
            let Some(parameter_id) = stated_id(parameter) else {
                continue;
            };
            let Some(declared) = signature.function.parameters.get(&parameter_id) else {
                return refuse(
                    call,
                    format!(
                        "names the parameter {parameter_id}, which {} does not have",
                        signature.function_name
                    ),
                );
            };
            if declared.mutable
                && matches!(argument, Expression::Select { .. } | Expression::Call(_))
            {
                return refuse(
                    call,
                    format!(
                        "feeds the mutable parameter `{}` with {}: what the function writes \
                         back needs a literal, a variable or a node argument to hold it",
                        declared.name,
                        argument.display(names)
                    ),
                );
            }
        }
        signatures.insert(function_id, signature.clone());
    }
    Ok(signatures)
}

/// `expression` with each literal argument of its calls held in a cell of its
/// own, an anonymous [`Expression::Variable`]: the call site's state. A
/// mutable parameter fed a literal starts from that literal and keeps what
/// the function writes back from one tick to the next, as a module leaf's
/// literal argument does. Two call sites of one function keep two states.
/// The calls that compute a module, function or parameter id get their cells
/// too; a literal id stays as it is.
pub(crate) fn with_call_site_cells(expression: Expression) -> Expression {
    let identifier = |expression: Expression| match expression {
        Expression::Call(_) | Expression::Select { .. } => with_call_site_cells(expression),
        expression => expression,
    };
    match expression {
        Expression::Call(call) => {
            let CallExpression {
                module,
                function,
                arguments,
            } = *call;
            Expression::Call(Box::new(CallExpression {
                module: identifier(module),
                function: identifier(function),
                arguments: arguments
                    .into_iter()
                    .map(|(parameter, argument)| {
                        let parameter = identifier(parameter);
                        let argument = match argument {
                            Expression::Value(value) => {
                                Expression::Variable(VariableCell::local_with(value))
                            }
                            Expression::Uuid(id) => Expression::Variable(VariableCell::local_with(
                                Value::ArrayU8(id.as_bytes().to_vec()),
                            )),
                            argument => with_call_site_cells(argument),
                        };
                        (parameter, argument)
                    })
                    .collect(),
            }))
        }
        Expression::Select { source, path } => Expression::Select {
            source: Box::new(with_call_site_cells(*source)),
            path,
        },
        expression => expression,
    }
}

/// Move each call-site cell `held` holds into the matching cell of
/// `expression`: the same node of a tree built again from an unchanged graph,
/// so the two have the same shape.
fn take_call_site_cells(expression: &Expression, held: &Expression) {
    match (expression, held) {
        (Expression::Call(call), Expression::Call(held)) => {
            take_call_site_cells(&call.module, &held.module);
            take_call_site_cells(&call.function, &held.function);
            for ((parameter, argument), (held_parameter, held)) in
                call.arguments.iter().zip(&held.arguments)
            {
                take_call_site_cells(parameter, held_parameter);
                take_call_site_cells(argument, held);
            }
        }
        (Expression::Select { source, .. }, Expression::Select { source: held, .. }) => {
            take_call_site_cells(source, held)
        }
        (Expression::Variable(cell), Expression::Variable(held)) => take_local(cell, held),
        _ => {}
    }
}
