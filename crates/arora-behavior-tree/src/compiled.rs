//! A behavior tree compiled to a flat program: its attached nodes in an array,
//! each with its arguments, children and reads resolved once, its activity in
//! two arrays of flags. A tick of it does what a tick of the interpreter does,
//! node for node, to the same store writes in the same order; it walks no
//! `Rc<Node>`, looks nothing up by id and registers no callable.
//!
//! [`CompiledInterpreter`] runs one as a device's behavior, in place of
//! [`BehaviorTreeInterpreter`](crate::behavior::BehaviorTreeInterpreter):
//! it loads a graph, compiles it at the next tick (or [`prepare`]), and ticks
//! it. It hosts no task run and takes no edit; the tree it runs is the graph
//! it loaded, its main behavior.
//!
//! The compiled program supports the control nodes, the status leaves,
//! `retry`, `inverter`, `timeout`, `is_true`, `equal`, `unpack`, `scatter`,
//! the core string nodes and module leaves. A tree naming another native (a
//! task-run node) is refused when compiled.
//!
//! [`prepare`]: arora_behavior::BehaviorInterpreter::prepare

use std::collections::HashMap;
use std::rc::Rc;

use arora_behavior::graph::Graph;
use arora_behavior::{
    BehaviorContext, BehaviorError, BehaviorInterpreter, BehaviorStatus, FunctionIndex,
    LoadedBehavior, Status,
};
use arora_types::call::{CallBridge, CallError};
use arora_types::data::{DataStore, Key, StateChange};
use arora_types::value::Value;
use uuid::Uuid;

use crate::error::BehaviorTreeError;
use crate::nodes::*;
use crate::schema::{Expression, Node, NodeParameterId, _RET_PARAM_ID};
use crate::variable::VariableCell;
use crate::{
    activated_parameter, argument_value, attempts_bound, clock_seconds, compute_expression,
    core_nodes, detached, is_native, seconds, write_back, BehaviorTree, Scope,
};

/// Where a native reads an argument: its cell, or an expression computed at
/// each read (a selection).
enum Arg {
    Cell(VariableCell),
    Computed(Expression),
}

/// An argument of a module leaf, in the order the call passes them.
struct LeafArg {
    parameter: Uuid,
    source: Arg,
    optional: bool,
}

/// A module leaf, resolved once.
struct Leaf {
    module: Uuid,
    function: Uuid,
    arguments: Vec<LeafArg>,
    /// The cells a mutated parameter writes back to: each bound parameter
    /// read from a cell, with whether it is optional.
    written: Vec<(Uuid, VariableCell, bool)>,
    /// The bound return's cell, and whether the function returns an optional.
    ret: Option<(VariableCell, bool)>,
    /// The `activated: bool` parameter the node leaves unbound.
    activated: Option<Uuid>,
}

/// What a node does when it ticks.
enum Op {
    Sequence,
    Fallback,
    Parallel,
    Inverter,
    Status(Status),
    SequenceStar(VariableCell),
    FallbackStar(VariableCell),
    Retry {
        bound: Option<Arg>,
        attempts: VariableCell,
    },
    Timeout {
        seconds: Arg,
        t: Arg,
        started: VariableCell,
    },
    IsTrue(Arg),
    Equal(Arg, Arg),
    /// `unpack`: its values, and the cells its bound ports write.
    Unpack {
        values: Arg,
        outputs: Option<crate::Outputs>,
    },
    /// `scatter`: its keys and values, and the slots its keys resolve to.
    Scatter {
        keys: Arg,
        values: Arg,
        outputs: Option<crate::Outputs>,
    },
    /// A core string node: its parameters' cells, a selection's computed
    /// into a cell of its own at each tick.
    Core {
        function: Uuid,
        parameters: Vec<(Uuid, Arg)>,
    },
    Leaf(Box<Leaf>),
    /// A function the index does not have: the node fails its tick with
    /// [`CallError::FunctionNotFound`], once it has pulled what it reads.
    Missing(Uuid),
}

/// The state cell of a node halting resets, and the value it resets to.
struct Reset {
    node: usize,
    cell: VariableCell,
    seed: Value,
}

/// A behavior tree's main behavior, compiled.
pub struct CompiledTree {
    /// The tree the program was compiled from: its cells, which the program
    /// reads and writes.
    tree: BehaviorTree,
    /// Its detached nodes.
    detached: DetachedProgram,
    /// The attached nodes, root first, each before its children.
    ops: Rc<[Op]>,
    ids: Vec<Uuid>,
    children: Rc<[Box<[usize]>]>,
    parents: Vec<usize>,
    /// The detached nodes each node brings up to date before it ticks.
    pulls: Vec<Option<Rc<[usize]>>>,
    /// The nodes halting resets, in id order.
    resets: Vec<Reset>,
    /// Whether each node was active after the last tick.
    active: Vec<bool>,
    /// The buffer the next tick's activity is computed in.
    next_active: Vec<bool>,
    /// The status each node returned this tick, if it ticked.
    ticked: Vec<Option<Status>>,
}

impl CompiledTree {
    /// Compile `tree`, a loaded tree, its functions found in `functions`;
    /// `inlining` names the functions its detached nodes compute in place.
    pub fn compile(
        tree: BehaviorTree,
        functions: &FunctionIndex,
        inlining: Option<&Inlining>,
    ) -> Result<Self, BehaviorTreeError> {
        tree.lower_detached(functions)?;
        let mut ops = Vec::new();
        let mut ids = Vec::new();
        let mut children: Vec<Vec<usize>> = Vec::new();
        let mut parents = Vec::new();
        let mut pulls = Vec::new();
        let mut resets = Vec::new();
        // Root first, then each node's children after it, depth first.
        let mut stack: Vec<(Rc<Node>, usize)> = vec![(tree.root.clone(), usize::MAX)];
        let mut index: HashMap<Uuid, usize> = HashMap::new();
        while let Some((node, parent)) = stack.pop() {
            if index.contains_key(&node.id) {
                return Err(inconsistent(format!(
                    "node {} is held twice: a compiled tree holds each node once",
                    node.id
                )));
            }
            let at = ops.len();
            index.insert(node.id, at);
            ids.push(node.id);
            parents.push(parent);
            if parent != usize::MAX {
                children[parent].push(at);
            }
            children.push(Vec::new());
            pulls.push(tree.detached.pulls_of(node.id));
            let (op, reset) = compile_node(&tree, &node, functions)?;
            if let Some((cell, seed)) = reset {
                resets.push(Reset {
                    node: at,
                    cell,
                    seed,
                });
            }
            ops.push(op);
            let held: Vec<Rc<Node>> = node
                .children
                .iter()
                .flatten()
                .map(|child| {
                    tree.node_index.get(child).cloned().ok_or_else(|| {
                        inconsistent(format!("node {} holds unknown node {child}", node.id))
                    })
                })
                .collect::<Result<_, _>>()?;
            // Pushed in reverse, so the first child is compiled first.
            for child in held.into_iter().rev() {
                stack.push((child, at));
            }
        }
        resets.sort_by_key(|reset| ids[reset.node]);
        let count = ops.len();
        let detached = DetachedProgram::new(&tree, inlining);
        Ok(Self {
            tree,
            detached,
            ops: ops.into(),
            ids,
            children: children.into_iter().map(Vec::into_boxed_slice).collect(),
            parents,
            pulls,
            resets,
            active: vec![false; count],
            next_active: vec![false; count],
            ticked: vec![None; count],
        })
    }

    /// Tick the tree once, as the interpreter ticks its main behavior: the
    /// root, then the halted nodes reset, then the detached sinks published.
    /// The root is active after a tick only while it runs.
    pub fn tick(&mut self, caller: &mut dyn CallBridge) -> Result<Status, BehaviorTreeError> {
        self.detached.tick += 1;
        let status = self.tick_node(0, caller);
        self.end_tick();
        let sinks = self.detached.tick_sinks(&self.tree, caller);
        // The root is ticked through the engine, which hands its error back
        // as a call error.
        let status = status.map_err(|e| BehaviorTreeError::CallError(e.into()))?;
        sinks?;
        Ok(status)
    }

    /// The nodes active from now on, and the reset of the ones halted.
    fn end_tick(&mut self) {
        let count = self.ops.len();
        let mut active = std::mem::take(&mut self.next_active);
        active.clear();
        active.resize(count, false);
        for at in 0..count {
            let running = self.ticked[at] == Some(Status::Running);
            active[at] = running && (at == 0 || active[self.parents[at]]);
        }
        for reset in &self.resets {
            let at = reset.node;
            let halted =
                (self.active[at] || self.ticked[at] == Some(Status::Running)) && !active[at];
            if halted {
                reset.cell.set(reset.seed.clone());
            }
        }
        self.next_active = std::mem::replace(&mut self.active, active);
        self.ticked.iter_mut().for_each(|status| *status = None);
    }

    /// Tick the node at `at`, recording what it returned.
    fn tick_node(
        &mut self,
        at: usize,
        caller: &mut dyn CallBridge,
    ) -> Result<Status, BehaviorTreeError> {
        let outcome = self.run_node(at, caller);
        self.ticked[at] = Some(*outcome.as_ref().unwrap_or(&Status::Failure));
        outcome
    }

    /// Tick a child: its error goes up as a call error, as a child ticked
    /// through its tick id hands it.
    fn tick_child(
        &mut self,
        at: usize,
        caller: &mut dyn CallBridge,
    ) -> Result<Status, BehaviorTreeError> {
        self.tick_node(at, caller)
            .map_err(|e| BehaviorTreeError::CallError(e.into()))
    }

    fn run_node(
        &mut self,
        at: usize,
        caller: &mut dyn CallBridge,
    ) -> Result<Status, BehaviorTreeError> {
        let first = !self.active[at];
        if let Some(pulls) = self.pulls[at].clone() {
            self.detached.pull(&pulls, &self.tree, caller)?;
        }
        let id = self.ids[at];
        // Held apart from `self`, which a child's tick borrows.
        let (ops, all_children) = (self.ops.clone(), self.children.clone());
        let op = &ops[at];
        let children: &[usize] = &all_children[at];
        let status = match op {
            Op::Status(status) => *status,
            Op::Sequence => {
                let mut status = Status::Success;
                for &child in children {
                    match self.tick_child(child, caller)? {
                        Status::Success => continue,
                        other => {
                            status = other;
                            break;
                        }
                    }
                }
                status
            }
            Op::Fallback => {
                if children.is_empty() {
                    Status::Success
                } else {
                    let mut status = Status::Failure;
                    for &child in children {
                        match self.tick_child(child, caller)? {
                            Status::Failure => continue,
                            other => {
                                status = other;
                                break;
                            }
                        }
                    }
                    status
                }
            }
            Op::Parallel => {
                let mut success = true;
                let mut failure = false;
                for &child in children {
                    match self.tick_child(child, caller)? {
                        Status::Success => continue,
                        Status::Failure => {
                            success = false;
                            failure = true;
                        }
                        Status::Running => success = false,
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
            Op::Inverter => {
                let [child] = children[..] else {
                    return Err(inconsistent(format!(
                        "inverter {id} needs exactly one child"
                    )));
                };
                match self.tick_child(child, caller)? {
                    Status::Success => Status::Failure,
                    Status::Failure => Status::Success,
                    Status::Running => Status::Running,
                }
            }
            Op::SequenceStar(index) | Op::FallbackStar(index) => {
                let (going, ending) = match op {
                    Op::SequenceStar(_) => (Status::Success, Status::Success),
                    _ => (Status::Failure, Status::Failure),
                };
                let mut current = match index.get_or_unit() {
                    Value::U16(index) => index,
                    _ => 0,
                };
                let mut status = ending;
                for &child in children.iter().skip(current as usize) {
                    let ticked = self.tick_child(child, caller)?;
                    if ticked == going {
                        current += 1;
                    } else {
                        status = ticked;
                        break;
                    }
                }
                if status != Status::Running {
                    current = 0;
                }
                index.set(Value::U16(current));
                status
            }
            Op::Retry { bound, attempts } => {
                let [child] = children[..] else {
                    return Err(inconsistent(format!("retry {id} needs exactly one child")));
                };
                let bound = match bound {
                    Some(bound) => attempts_bound(&self.argument(
                        bound,
                        id,
                        RETRY_NUM_ATTEMPTS_PARAM_ID,
                        caller,
                    )?),
                    None => None,
                };
                let count = match attempts.get_or_unit() {
                    Value::U32(attempts) => attempts,
                    _ => 0,
                };
                if bound == Some(0) {
                    attempts.set(Value::U32(0));
                    return Ok(Status::Failure);
                }
                match self.tick_child(child, caller)? {
                    Status::Success => {
                        attempts.set(Value::U32(0));
                        Status::Success
                    }
                    Status::Running => Status::Running,
                    Status::Failure => {
                        let count = count.saturating_add(1);
                        if bound.is_none_or(|bound| i64::from(count) < bound) {
                            attempts.set(Value::U32(count));
                            Status::Running
                        } else {
                            attempts.set(Value::U32(0));
                            Status::Failure
                        }
                    }
                }
            }
            Op::Timeout {
                seconds: limit,
                t,
                started,
            } => {
                let [child] = children[..] else {
                    return Err(inconsistent(format!(
                        "timeout {id} needs exactly one child"
                    )));
                };
                let refuse = |what: String| inconsistent(format!("timeout {id}: {what}"));
                let limit = self.argument(limit, id, TIMEOUT_SECONDS_PARAM_ID, caller)?;
                let limit = seconds(&limit).ok_or_else(|| refuse(format!("seconds {limit:?}")))?;
                let now = self.argument(t, id, TIMEOUT_T_PARAM_ID, caller)?;
                let now_seconds = clock_seconds(&now)
                    .ok_or_else(|| refuse(format!("the clock t reads {now:?}")))?;
                let mut since = started.get_or_unit();
                if first || clock_seconds(&since).is_none() {
                    since = now.clone();
                }
                let elapsed = match (&now, &since) {
                    (Value::U64(now), Value::U64(since)) => now.saturating_sub(*since) as f64 / 1e9,
                    _ => now_seconds - clock_seconds(&since).unwrap_or(now_seconds),
                };
                let status = if limit <= 0.0 || elapsed >= limit {
                    Status::Failure
                } else {
                    self.tick_child(child, caller)?
                };
                started.set(if status == Status::Running {
                    since
                } else {
                    Value::Unit
                });
                status
            }
            Op::IsTrue(value) => match self.argument(value, id, IS_TRUE_VALUE_PARAM_ID, caller)? {
                Value::Boolean(true) => Status::Success,
                Value::Boolean(false) => Status::Failure,
                other => {
                    return Err(inconsistent(format!(
                        "is_true {id}: {other:?} is not a bool"
                    )))
                }
            },
            Op::Equal(a, b) => {
                let a = self.argument(a, id, EQUAL_A_PARAM_ID, caller)?;
                let b = self.argument(b, id, EQUAL_B_PARAM_ID, caller)?;
                if a == b {
                    Status::Success
                } else {
                    Status::Failure
                }
            }
            Op::Unpack { values, outputs } => {
                let Some(crate::Outputs::Ports(outputs)) = outputs else {
                    return Err(inconsistent(format!(
                        "Unpack node {id} has no bound outputs"
                    )));
                };
                match self
                    .argument(values, id, UNPACK_VALUES_PARAM_ID, caller)?
                    .into_elements()
                {
                    Ok(values) if values.len() >= outputs.len() => {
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
            Op::Scatter {
                keys,
                values,
                outputs,
            } => {
                let Some(crate::Outputs::Keys(scatter)) = outputs else {
                    return Err(inconsistent(format!("Scatter node {id} is not bound")));
                };
                scatter.write(
                    self.argument(keys, id, SCATTER_KEYS_PARAM_ID, caller)?,
                    self.argument(values, id, SCATTER_VALUES_PARAM_ID, caller)?,
                )?
            }
            Op::Core {
                function,
                parameters,
            } => {
                let mut cells: Vec<(Uuid, VariableCell)> = Vec::with_capacity(parameters.len());
                for (parameter, source) in parameters {
                    let cell = match source {
                        Arg::Cell(cell) => cell.clone(),
                        Arg::Computed(_) => {
                            VariableCell::local_with(self.argument(source, id, *parameter, caller)?)
                        }
                    };
                    cells.push((*parameter, cell));
                }
                return core_nodes::tick_core_node(*function, id, |parameter| {
                    cells
                        .iter()
                        .find(|(id, _)| *id == parameter)
                        .map(|(_, cell)| cell.clone())
                        .ok_or_else(|| {
                            inconsistent(format!(
                                "node parameter {} was not found",
                                NodeParameterId {
                                    node: id,
                                    parameter
                                }
                            ))
                        })
                })?
                .ok_or_else(|| inconsistent(format!("node {id} is no core node")));
            }
            Op::Leaf(leaf) => self.call_leaf(leaf, id, first, caller)?,
            Op::Missing(function) => {
                return Err(BehaviorTreeError::CallError(CallError::FunctionNotFound {
                    id: *function,
                }))
            }
        };
        Ok(status)
    }

    /// The value of a native's argument: its cell's, `()` when unset, or the
    /// selection computed.
    fn argument(
        &self,
        source: &Arg,
        node: Uuid,
        parameter: Uuid,
        caller: &mut dyn CallBridge,
    ) -> Result<Value, BehaviorTreeError> {
        match source {
            Arg::Cell(cell) => Ok(cell.get_or_unit()),
            Arg::Computed(expression) => {
                let variables = self.tree.variables.borrow();
                compute_expression(
                    Scope {
                        variables: &variables,
                        node_parameters_variables: &self.tree.node_arg_variables,
                        calls: &FunctionIndex::new(),
                    },
                    expression,
                    caller,
                    &NodeParameterId { node, parameter },
                )
            }
        }
    }

    /// Call a module leaf: its arguments in its function's parameter order,
    /// then what it mutated and its return written back.
    fn call_leaf(
        &self,
        leaf: &Leaf,
        node: Uuid,
        first: bool,
        caller: &mut dyn CallBridge,
    ) -> Result<Status, BehaviorTreeError> {
        let mut args: Vec<(Uuid, Value)> = Vec::with_capacity(leaf.arguments.len() + 1);
        for argument in &leaf.arguments {
            let value = match &argument.source {
                Arg::Cell(cell) => cell.get(),
                Arg::Computed(_) => {
                    Some(self.argument(&argument.source, node, argument.parameter, caller)?)
                        .filter(|value| *value != Value::Unit)
                }
            };
            args.push((argument.parameter, argument_value(value, argument.optional)));
        }
        if let Some(parameter) = leaf.activated {
            args.push((parameter, Value::Boolean(first)));
        }
        let result = caller
            .arora_call_values(Some(leaf.module), leaf.function, args)
            .map_err(BehaviorTreeError::CallError)?;
        for mutated in result.mutated {
            if leaf.arguments.iter().any(|argument| {
                argument.parameter == mutated.id && matches!(argument.source, Arg::Computed(_))
            }) {
                continue;
            }
            let (cell, optional) = leaf
                .written
                .iter()
                .find(|(id, _, _)| *id == mutated.id)
                .map(|(_, cell, optional)| (cell, *optional))
                .ok_or_else(|| BehaviorTreeError::InternalError {
                    message: format!(
                        "mutated parameter {} does not correspond to any local variable",
                        mutated.id
                    ),
                })?;
            write_back(cell, *mutated.value, optional);
        }
        Ok(match &leaf.ret {
            Some((cell, optional)) => {
                write_back(cell, result.ret, *optional);
                Status::Success
            }
            None => result.ret.try_into().unwrap_or(Status::Success),
        })
    }
}

fn inconsistent(message: String) -> BehaviorTreeError {
    BehaviorTreeError::InconsistentTreeError { message }
}

/// The cell of `node`'s argument for `parameter`.
fn cell_of(
    tree: &BehaviorTree,
    node: &Node,
    parameter: Uuid,
) -> Result<VariableCell, BehaviorTreeError> {
    tree.node_arg_variables
        .get(&NodeParameterId {
            node: node.id,
            parameter,
        })
        .cloned()
        .ok_or_else(|| {
            inconsistent(format!(
                "node parameter {} was not found",
                NodeParameterId {
                    node: node.id,
                    parameter
                }
            ))
        })
}

/// Where a native reads `parameter`: a selection is computed, a call refused
/// (no text or graph tree has one), anything else read from its cell.
fn arg_of(tree: &BehaviorTree, node: &Node, parameter: Uuid) -> Result<Arg, BehaviorTreeError> {
    match node.arguments.get(&parameter) {
        Some(Expression::Call(_)) => Err(unsupported(node, "a call in an argument")),
        Some(expression @ Expression::Select { .. }) => Ok(Arg::Computed(expression.clone())),
        Some(_) => match tree.node_arg_variables.get(&NodeParameterId {
            node: node.id,
            parameter,
        }) {
            Some(cell) => Ok(Arg::Cell(cell.clone())),
            None => Ok(Arg::Computed(node.arguments[&parameter].clone())),
        },
        None => Err(inconsistent(format!(
            "{} has no argument",
            NodeParameterId {
                node: node.id,
                parameter
            }
        ))),
    }
}

fn unsupported(node: &Node, what: &str) -> BehaviorTreeError {
    inconsistent(format!(
        "node {}: a compiled tree does not support {what}",
        node.id
    ))
}

/// The op of `node`, and the state cell halting resets with its seed.
#[allow(clippy::type_complexity)]
fn compile_node(
    tree: &BehaviorTree,
    node: &Node,
    functions: &FunctionIndex,
) -> Result<(Op, Option<(VariableCell, Value)>), BehaviorTreeError> {
    let seeded = |parameter: Uuid| -> Result<(VariableCell, Value), BehaviorTreeError> {
        let cell = cell_of(tree, node, parameter)?;
        let (_, seed) = crate::text::seed(node.function)
            .ok_or_else(|| inconsistent(format!("node {} has no seeded state", node.id)))?;
        Ok((cell, seed))
    };
    let op = match node.function {
        SEQ_FUNCTION_ID => Op::Sequence,
        FALLBACK_FUNCTION_ID => Op::Fallback,
        PARALLEL_FUNCTION_ID => Op::Parallel,
        INVERTER_FUNCTION_ID => Op::Inverter,
        SUCCEED_FUNCTION_ID => Op::Status(Status::Success),
        FAIL_FUNCTION_ID => Op::Status(Status::Failure),
        RUN_FUNCTION_ID => Op::Status(Status::Running),
        SEQ_STAR_FUNCTION_ID => {
            let (cell, seed) = seeded(SEQ_STAR_CURRENT_INDEX_PARAM_ID)?;
            return Ok((Op::SequenceStar(cell.clone()), Some((cell, seed))));
        }
        FALLBACK_STAR_FUNCTION_ID => {
            let (cell, seed) = seeded(FALLBACK_STAR_CURRENT_INDEX_PARAM_ID)?;
            return Ok((Op::FallbackStar(cell.clone()), Some((cell, seed))));
        }
        RETRY_FUNCTION_ID => {
            let (cell, seed) = seeded(RETRY_ATTEMPTS_PARAM_ID)?;
            let bound = if node.arguments.contains_key(&RETRY_NUM_ATTEMPTS_PARAM_ID) {
                Some(arg_of(tree, node, RETRY_NUM_ATTEMPTS_PARAM_ID)?)
            } else {
                None
            };
            return Ok((
                Op::Retry {
                    bound,
                    attempts: cell.clone(),
                },
                Some((cell, seed)),
            ));
        }
        TIMEOUT_FUNCTION_ID => {
            let (cell, seed) = seeded(TIMEOUT_STARTED_PARAM_ID)?;
            return Ok((
                Op::Timeout {
                    seconds: arg_of(tree, node, TIMEOUT_SECONDS_PARAM_ID)?,
                    t: arg_of(tree, node, TIMEOUT_T_PARAM_ID)?,
                    started: cell.clone(),
                },
                Some((cell, seed)),
            ));
        }
        IS_TRUE_FUNCTION_ID => Op::IsTrue(arg_of(tree, node, IS_TRUE_VALUE_PARAM_ID)?),
        UNPACK_FUNCTION_ID => Op::Unpack {
            values: arg_of(tree, node, UNPACK_VALUES_PARAM_ID)?,
            outputs: tree.outputs.get(&node.id).cloned(),
        },
        SCATTER_FUNCTION_ID => Op::Scatter {
            keys: arg_of(tree, node, SCATTER_KEYS_PARAM_ID)?,
            values: arg_of(tree, node, SCATTER_VALUES_PARAM_ID)?,
            outputs: tree.outputs.get(&node.id).cloned(),
        },
        EQUAL_FUNCTION_ID => Op::Equal(
            arg_of(tree, node, EQUAL_A_PARAM_ID)?,
            arg_of(tree, node, EQUAL_B_PARAM_ID)?,
        ),
        function if core_nodes::core_node_parameters(function).is_some() => {
            let writes = detached::native_writes(function);
            let mut parameters = Vec::new();
            for parameter in core_nodes::core_node_parameters(function).unwrap_or_default() {
                let source = match node.arguments.get(&parameter.id) {
                    Some(Expression::Call(_)) => {
                        return Err(unsupported(node, "a call in an argument"))
                    }
                    Some(expression @ Expression::Select { .. })
                        if !writes.contains(&parameter.id) =>
                    {
                        Arg::Computed(expression.clone())
                    }
                    _ => match tree.node_arg_variables.get(&NodeParameterId {
                        node: node.id,
                        parameter: parameter.id,
                    }) {
                        Some(cell) => Arg::Cell(cell.clone()),
                        // An unbound parameter: the node fails as the
                        // interpreter's does, finding no cell.
                        None => continue,
                    },
                };
                parameters.push((parameter.id, source));
            }
            Op::Core {
                function,
                parameters,
            }
        }
        function if is_native(function) => {
            return Err(unsupported(node, &format!("the native node {function}")))
        }
        function => match functions.get(&function) {
            None => Op::Missing(function),
            Some(module_function) => {
                if node
                    .children
                    .as_ref()
                    .is_some_and(|children| !children.is_empty())
                {
                    return Err(unsupported(node, "a module function with children"));
                }
                let signature = &module_function.function;
                let order: Vec<Uuid> =
                    crate::display::ordered(&node.arguments, Some(module_function))
                        .into_iter()
                        .map(|(parameter, _)| parameter)
                        .collect();
                let mut arguments = Vec::new();
                let mut written = Vec::new();
                let mut ret = None;
                for parameter in order {
                    let optional = crate::is_optional(signature, &parameter);
                    let source = match &node.arguments[&parameter] {
                        Expression::Call(_) => {
                            return Err(unsupported(node, "a call in an argument"))
                        }
                        expression @ Expression::Select { .. } => Arg::Computed(expression.clone()),
                        _ => {
                            let cell = cell_of(tree, node, parameter)?;
                            if parameter == _RET_PARAM_ID {
                                ret = Some((cell, signature.return_ty.is_option()));
                                continue;
                            }
                            written.push((parameter, cell.clone(), optional));
                            Arg::Cell(cell)
                        }
                    };
                    if parameter == _RET_PARAM_ID {
                        return Err(unsupported(node, "a selection bound to a return"));
                    }
                    arguments.push(LeafArg {
                        parameter,
                        source,
                        optional,
                    });
                }
                Op::Leaf(Box::new(Leaf {
                    module: module_function.module_id,
                    function,
                    arguments,
                    written,
                    ret,
                    activated: activated_parameter(node, signature),
                }))
            }
        },
    };
    Ok((op, None))
}

/// A device's behavior run as a compiled tree: the graph it loads, compiled
/// at its next tick, then ticked. It writes the behavior's revision as the
/// tree interpreter does, hosts no task run and takes no edit.
#[derive(Default)]
pub struct CompiledInterpreter {
    inlining: Option<Inlining>,
    graph: Option<Graph>,
    compiled: Option<CompiledTree>,
    revision: u64,
    written_revision: Option<u64>,
}

impl CompiledInterpreter {
    /// An interpreter with nothing loaded.
    pub fn new() -> Self {
        Self::default()
    }

    /// The functions its detached nodes compute in place rather than call.
    pub fn with_inlining(mut self, inlining: Inlining) -> Self {
        self.inlining = Some(inlining);
        self
    }

    fn write_revision(&mut self, store: &dyn DataStore) -> Result<(), BehaviorError> {
        if self.written_revision == Some(self.revision) {
            return Ok(());
        }
        store
            .write(StateChange::set(
                Key::from(arora_behavior::built_in::BEHAVIOR_REVISION),
                Value::U64(self.revision),
            ))
            .map_err(|e| {
                behavior_error(format!(
                    "{}: writing the behavior's revision: {e}",
                    arora_behavior::built_in::BEHAVIOR_REVISION
                ))
            })?;
        self.written_revision = Some(self.revision);
        Ok(())
    }

    fn compile_if_loaded(&mut self, ctx: &mut BehaviorContext) -> Result<(), BehaviorError> {
        if self.compiled.is_some() {
            return Ok(());
        }
        let Some(graph) = &self.graph else {
            return Ok(());
        };
        let store = ctx.store.clone_box();
        let resolver = move |name: &str| Some(store.slot(&Key::from(name)));
        let tree = crate::graph::build_behavior_tree(graph, &resolver)
            .map_err(|e| behavior_error(format!("behavior tree: {e:?}")))?;
        self.compiled = Some(
            CompiledTree::compile(tree, ctx.functions, self.inlining.as_ref())
                .map_err(|e| behavior_error(format!("behavior tree: {e:?}")))?,
        );
        Ok(())
    }
}

fn behavior_error(message: String) -> BehaviorError {
    BehaviorError { message }
}

impl BehaviorInterpreter for CompiledInterpreter {
    fn prepare(&mut self, ctx: &mut BehaviorContext) -> Result<(), BehaviorError> {
        self.compile_if_loaded(ctx)
    }

    fn tick(&mut self, ctx: &mut BehaviorContext) -> Result<BehaviorStatus, BehaviorError> {
        self.write_revision(ctx.store)?;
        self.compile_if_loaded(ctx)?;
        if let Some(compiled) = &mut self.compiled {
            compiled
                .tick(ctx.call_bridge)
                .map_err(|e| behavior_error(format!("behavior tree: {e:?}")))?;
        }
        Ok(BehaviorStatus::Running)
    }

    fn load(&mut self, graph: Graph) -> Result<(), BehaviorError> {
        if self.graph.as_ref() != Some(&graph) {
            self.revision += 1;
        }
        self.graph = Some(graph);
        self.compiled = None;
        Ok(())
    }

    fn read(&self) -> Result<LoadedBehavior, BehaviorError> {
        Ok(LoadedBehavior {
            revision: self.revision,
            graph: self.graph.clone().unwrap_or_default(),
        })
    }
}

/// A function a module answers purely, in process, which a compiled tree
/// may evaluate in place of calling it: for a node's arguments by
/// parameter, in order, the answer to their values, or `None` when it does
/// not answer those values (the node then calls the function). Its answer
/// must be the call's, to the bit.
pub type Inline = Box<dyn Fn(&[Option<&Value>]) -> Option<Value>>;

/// What a compiled tree inlines: for a function and the parameters a node
/// passes, in order, its [`Inline`] form, if it has one.
pub type Inlining = Rc<dyn Fn(Uuid, &[Uuid]) -> Option<Inline>>;

/// A detached node's cache, as the interpreter keeps it.
#[derive(Default)]
struct DetachedCache {
    tick: u64,
    arguments: Option<Vec<Value>>,
    outputs: Vec<(Uuid, Value)>,
    failed: Option<String>,
}

/// The detached nodes, compiled: what lowering found of each, and its cache.
/// They are evaluated as the interpreter evaluates them, but for a node whose
/// function is inlined, computed in place rather than called.
struct DetachedProgram {
    ids: Vec<Uuid>,
    /// Whether each node is a sink, whose outputs its cache keeps to publish.
    sinks: Vec<bool>,
    functions: Vec<Uuid>,
    lowered: detached::Lowered,
    inline: Vec<Option<Inline>>,
    caches: Vec<DetachedCache>,
    tick: u64,
    stack: Vec<(usize, usize)>,
}

impl DetachedProgram {
    fn new(tree: &BehaviorTree, inlining: Option<&Inlining>) -> Self {
        let lowered = std::mem::take(&mut *tree.detached.lowered.borrow_mut());
        let nodes = &tree.detached.nodes;
        let inline = (0..nodes.len())
            .map(|at| {
                let inlining = inlining?;
                let outputs = &lowered.outputs[at];
                // Only a node whose arguments all read cells and that
                // outputs its return alone.
                if !lowered.cells_only[at]
                    || outputs.len() != 1
                    || outputs[0].port != _RET_PARAM_ID
                    || lowered.arguments[at].len() > INLINED_ARGUMENTS
                    || lowered.arguments[at]
                        .iter()
                        .any(|argument| argument.optional)
                {
                    return None;
                }
                let parameters: Vec<Uuid> = lowered.arguments[at]
                    .iter()
                    .map(|argument| argument.parameter)
                    .collect();
                inlining(nodes[at].function, &parameters)
            })
            .collect();
        let mut sinks = vec![false; nodes.len()];
        for &at in &lowered.sinks {
            sinks[at] = true;
        }
        Self {
            ids: nodes.iter().map(|node| node.id).collect(),
            sinks,
            functions: nodes.iter().map(|node| node.function).collect(),
            caches: (0..nodes.len()).map(|_| DetachedCache::default()).collect(),
            inline,
            lowered,
            tick: 0,
            stack: Vec::new(),
        }
    }

    fn scope<'a>(
        &'a self,
        tree: &'a BehaviorTree,
        variables: &'a HashMap<Uuid, VariableCell>,
    ) -> Scope<'a> {
        Scope {
            variables,
            node_parameters_variables: &tree.node_arg_variables,
            calls: &self.lowered.signatures,
        }
    }

    fn pull(
        &mut self,
        nodes: &[usize],
        tree: &BehaviorTree,
        caller: &mut dyn CallBridge,
    ) -> Result<(), BehaviorTreeError> {
        for &at in nodes {
            self.bring_up_to_date(at, tree, caller)?;
        }
        Ok(())
    }

    fn tick_sinks(
        &mut self,
        tree: &BehaviorTree,
        caller: &mut dyn CallBridge,
    ) -> Result<(), BehaviorTreeError> {
        let mut failure = None;
        for i in 0..self.lowered.sinks.len() {
            let at = self.lowered.sinks[i];
            if let Err(error) = self.bring_up_to_date(at, tree, caller) {
                failure.get_or_insert(error);
            }
        }
        for &at in &self.lowered.sinks {
            if self.caches[at].failed.is_some() {
                continue;
            }
            for output in &self.lowered.outputs[at] {
                let value = self.caches[at]
                    .outputs
                    .iter()
                    .find(|(port, _)| *port == output.port)
                    .map(|(_, value)| value);
                if let (Some(key), Some(value)) = (&output.publish, value) {
                    write_back(key, value.clone(), output.optional);
                }
            }
        }
        for i in 0..self.lowered.observed.len() {
            let at = self.lowered.observed[i];
            if let Err(error) = self.bring_up_to_date(at, tree, caller) {
                failure.get_or_insert(error);
            }
        }
        failure.map_or(Ok(()), Err)
    }

    fn this_tick(&self, at: usize) -> Option<Result<(), BehaviorTreeError>> {
        let cache = &self.caches[at];
        (cache.tick == self.tick).then(|| match &cache.failed {
            None => Ok(()),
            Some(why) => Err(BehaviorTreeError::CallError(CallError::Generic {
                message: format!("detached node {} failed this tick: {why}", self.ids[at]),
            })),
        })
    }

    fn bring_up_to_date(
        &mut self,
        at: usize,
        tree: &BehaviorTree,
        caller: &mut dyn CallBridge,
    ) -> Result<(), BehaviorTreeError> {
        if let Some(outcome) = self.this_tick(at) {
            return outcome;
        }
        let mut stack = std::mem::take(&mut self.stack);
        stack.clear();
        stack.push((at, 0));
        let outcome = self.bring_up(&mut stack, tree, caller);
        self.stack = stack;
        outcome
    }

    fn bring_up(
        &mut self,
        stack: &mut Vec<(usize, usize)>,
        tree: &BehaviorTree,
        caller: &mut dyn CallBridge,
    ) -> Result<(), BehaviorTreeError> {
        while let Some((node, next)) = stack.last_mut() {
            let node = *node;
            let failure = if let Some(read) = self.lowered.reads[node].get(*next).copied() {
                *next += 1;
                match self.this_tick(read) {
                    None => {
                        stack.push((read, 0));
                        continue;
                    }
                    Some(Ok(())) => continue,
                    Some(Err(failure)) => failure,
                }
            } else {
                match self.evaluate(node, tree, caller) {
                    Ok(()) => {
                        stack.pop();
                        self.caches[node].tick = self.tick;
                        self.caches[node].failed = None;
                        continue;
                    }
                    Err(failure) => failure,
                }
            };
            let why = failure.to_string();
            for (waiting, _) in stack.iter() {
                self.caches[*waiting].tick = self.tick;
                self.caches[*waiting].failed = Some(why.clone());
            }
            return Err(failure);
        }
        Ok(())
    }

    fn evaluate(
        &mut self,
        at: usize,
        tree: &BehaviorTree,
        caller: &mut dyn CallBridge,
    ) -> Result<(), BehaviorTreeError> {
        let lowered = &self.lowered;
        let outputs = &lowered.outputs[at];
        // Inlined: computed from the cells in place, when the function
        // answers these values; the cache then holds no arguments, so a
        // later call compares with none.
        if let Some(inline) = &self.inline[at] {
            let arguments = &lowered.arguments[at];
            // Each argument read in place: a tree-local cell borrowed, a
            // store key's value copied out. An absent value passes `()`, as
            // to a parameter that is not optional.
            let mut held: [Option<Held>; INLINED_ARGUMENTS] = Default::default();
            for (argument, held) in arguments.iter().zip(held.iter_mut()) {
                let detached::Source::Cell(cell) = &argument.source else {
                    unreachable!("an inlined node's arguments all read cells")
                };
                *held = cell.as_ref().map(Held::of);
            }
            let mut lent: [Option<&Value>; INLINED_ARGUMENTS] = [None; INLINED_ARGUMENTS];
            for (held, lent) in held.iter().zip(lent.iter_mut()).take(arguments.len()) {
                *lent = Some(held.as_ref().and_then(Held::value).unwrap_or(&Value::Unit));
            }
            let answer = inline(&lent[..arguments.len()]);
            drop(held);
            if let Some(ret) = answer {
                let output = &outputs[0];
                let cache = &mut self.caches[at];
                cache.arguments = None;
                if self.sinks[at] {
                    cache.outputs.clear();
                    cache.outputs.push((_RET_PARAM_ID, ret.clone()));
                }
                write_back(&output.cell, ret, output.optional);
                return Ok(());
            }
        }
        for output in outputs {
            if let (true, Some(key)) = (output.port != _RET_PARAM_ID, &output.publish) {
                output.cell.set_opt(key.get());
            }
        }
        let mut known_changed = false;
        if lowered.cells_only[at] {
            let unchanged = match &self.caches[at].arguments {
                Some(cached) => {
                    let unchanged = cached.len() == lowered.arguments[at].len()
                        && lowered.arguments[at]
                            .iter()
                            .zip(cached)
                            .all(|(argument, cached)| {
                                let detached::Source::Cell(cell) = &argument.source else {
                                    return false;
                                };
                                detached::holds_argument(cell.as_ref(), cached, argument.optional)
                            });
                    known_changed = !unchanged;
                    unchanged
                }
                None => false,
            };
            if unchanged {
                if lowered.rewrites[at] {
                    self.rewrite(at);
                }
                return Ok(());
            }
        }
        let mut values = Vec::with_capacity(lowered.arguments[at].len());
        {
            let variables = tree.variables.borrow();
            let scope = self.scope(tree, &variables);
            for argument in &lowered.arguments[at] {
                let value = match &argument.source {
                    detached::Source::Computed(expression) => {
                        let np = NodeParameterId {
                            node: self.ids[at],
                            parameter: argument.parameter,
                        };
                        Some(compute_expression(scope, expression, caller, &np)?)
                            .filter(|value| *value != Value::Unit)
                    }
                    detached::Source::Cell(cell) => cell.as_ref().and_then(VariableCell::get),
                };
                values.push(argument_value(value, argument.optional));
            }
        }
        let changed = known_changed || self.caches[at].arguments.as_ref() != Some(&values);
        if !changed {
            if lowered.rewrites[at] {
                self.rewrite(at);
            }
            return Ok(());
        }
        let module_id = lowered.modules[at].ok_or(BehaviorTreeError::CallError(
            CallError::FunctionNotFound {
                id: self.functions[at],
            },
        ))?;
        let args: Vec<(Uuid, &Value)> = lowered.arguments[at]
            .iter()
            .zip(&values)
            .map(|(argument, value)| (argument.parameter, value))
            .collect();
        let result = caller
            .arora_call_borrowed(Some(module_id), self.functions[at], &args)
            .map_err(BehaviorTreeError::CallError)?;
        let mut results: Vec<(Uuid, Value)> =
            Vec::with_capacity(outputs.len().max(1 + result.mutated.len()));
        if outputs.len() > 1 {
            for (argument, value) in lowered.arguments[at].iter().zip(&values) {
                if outputs
                    .iter()
                    .any(|output| output.port == argument.parameter)
                {
                    results.push((argument.parameter, value.clone()));
                }
            }
        }
        results.push((_RET_PARAM_ID, result.ret));
        for mutated in result.mutated {
            match results.iter_mut().find(|(port, _)| *port == mutated.id) {
                Some((_, value)) => *value = *mutated.value,
                None => results.push((mutated.id, *mutated.value)),
            }
        }
        for output in outputs {
            if let Some((_, value)) = results.iter().find(|(port, _)| *port == output.port) {
                write_back(&output.cell, value.clone(), output.optional);
            }
        }
        let cache = &mut self.caches[at];
        cache.arguments = Some(values);
        cache.outputs = results;
        Ok(())
    }

    fn rewrite(&self, at: usize) {
        for output in &self.lowered.outputs[at] {
            if let Some((_, value)) = self.caches[at]
                .outputs
                .iter()
                .find(|(port, _)| *port == output.port)
            {
                write_back(&output.cell, value.clone(), output.optional);
            }
        }
    }
}

/// The most arguments an inlined node passes.
const INLINED_ARGUMENTS: usize = 9;

/// A cell's value held for reading: a tree-local cell's borrowed, a store
/// key's copied out.
enum Held<'a> {
    Borrowed(std::cell::Ref<'a, Option<Value>>),
    Owned(Option<Value>),
}

impl<'a> Held<'a> {
    fn of(cell: &'a VariableCell) -> Self {
        match cell {
            VariableCell::Local(cell) => Held::Borrowed(cell.borrow()),
            VariableCell::Stored(slot) => Held::Owned(slot.get()),
        }
    }

    fn value(&self) -> Option<&Value> {
        match self {
            Held::Borrowed(value) => value.as_ref(),
            Held::Owned(value) => value.as_ref(),
        }
    }
}
