//! A behavior tree compiled to a flat program: its attached nodes in an array,
//! each with its arguments, children and reads resolved once, its activity in
//! two arrays of flags, its tree-local cells side by side in one array. A tick
//! of it does what a tick of the interpreter does, node for node, to the same
//! store writes in the same order; it walks no `Rc<Node>`, looks nothing up
//! by id, registers no callable and reaches no cell through a pointer of its
//! own.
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
use arora_types::data::{DataStore, Key, Slot, StateChange};
use arora_types::value::Value;
use uuid::Uuid;

use crate::error::BehaviorTreeError;
use crate::nodes::*;
use crate::schema::{Expression, Node, NodeParameterId, _RET_PARAM_ID};
use crate::variable::VariableCell;
use crate::{
    activated_parameter, argument_value, attempts_bound, clock_seconds, core_nodes, detached,
    is_native, seconds, select, BehaviorTree,
};

/// A cell of the compiled tree: a tree-local cell, by its place in the
/// tree's array of them, or a store key's slot.
#[derive(Clone)]
enum CellRef {
    Local(u32),
    Stored(Rc<dyn Slot>),
}

/// The tree-local cells, side by side.
#[derive(Default)]
struct Cells {
    locals: Vec<Option<Value>>,
}

impl Cells {
    fn get(&self, cell: &CellRef) -> Option<Value> {
        match cell {
            CellRef::Local(at) => self.locals[*at as usize].clone(),
            CellRef::Stored(slot) => slot.get(),
        }
    }

    fn get_or_unit(&self, cell: &CellRef) -> Value {
        self.get(cell).unwrap_or(Value::Unit)
    }

    fn set_opt(&mut self, cell: &CellRef, value: Option<Value>) {
        match cell {
            CellRef::Local(at) => self.locals[*at as usize] = value,
            CellRef::Stored(slot) => {
                let _ = slot.set(value);
            }
        }
    }

    fn set(&mut self, cell: &CellRef, value: Value) {
        self.set_opt(cell, Some(value));
    }

    /// As [`write_back`](crate::write_back) writes a cell.
    fn write_back(&mut self, cell: &CellRef, value: Value, optional: bool) {
        match value {
            Value::Option(Some(value)) if optional => self.set(cell, *value),
            Value::Option(None) if optional => {
                let set = match cell {
                    CellRef::Local(at) => self.locals[*at as usize].is_some(),
                    CellRef::Stored(slot) => slot.get().is_some(),
                };
                if set {
                    self.set_opt(cell, None);
                }
            }
            value => self.set(cell, value),
        }
    }

    /// As [`holds_argument`](detached::holds_argument) compares a cell with
    /// the argument of a call.
    fn holds_argument(&self, cell: Option<&CellRef>, cached: &Value, optional: bool) -> bool {
        let matches = |value: Option<&Value>| match value {
            Some(value @ Value::Option(_)) => cached == value,
            Some(value) if optional => {
                matches!(cached, Value::Option(Some(inner)) if **inner == *value)
            }
            Some(value) => cached == value,
            None if optional => matches!(cached, Value::Option(None)),
            None => matches!(cached, Value::Unit),
        };
        match cell {
            Some(CellRef::Local(at)) => matches(self.locals[*at as usize].as_ref()),
            Some(CellRef::Stored(slot)) => matches(slot.get().as_ref()),
            None => matches(None),
        }
    }
}

/// The cells of a tree, each given its place as it is compiled.
struct CellMap {
    cells: Cells,
    locals: HashMap<usize, u32>,
}

impl CellMap {
    fn of(&mut self, cell: &VariableCell) -> CellRef {
        match cell {
            VariableCell::Local(local) => {
                let key = Rc::as_ptr(local) as *const () as usize;
                let cells = &mut self.cells;
                let at = *self.locals.entry(key).or_insert_with(|| {
                    cells.locals.push(local.borrow().clone());
                    (cells.locals.len() - 1) as u32
                });
                CellRef::Local(at)
            }
            VariableCell::Stored(slot) => CellRef::Stored(slot.clone()),
        }
    }
}

/// An argument computed at each read: a cell's value, a literal, or a
/// selection out of either.
enum Expr {
    Const(Value),
    Cell(CellRef),
    Select(Box<Expr>, Key),
}

impl Expr {
    /// The expression's value, as [`compute_expression`](crate::compute_expression)
    /// computes it.
    fn value(&self, cells: &Cells) -> Result<Value, BehaviorTreeError> {
        match self {
            Expr::Const(value) => Ok(value.clone()),
            Expr::Cell(cell) => Ok(cells.get_or_unit(cell)),
            Expr::Select(source, path) => select(path, &source.value(cells)?),
        }
    }
}

/// Where a native reads an argument: its cell, or an expression computed at
/// each read (a selection).
enum Arg {
    Cell(CellRef),
    Computed(Expr),
}

impl Arg {
    /// A native's argument: its cell's value, `()` when unset, or the
    /// selection computed.
    fn value(&self, cells: &Cells) -> Result<Value, BehaviorTreeError> {
        match self {
            Arg::Cell(cell) => Ok(cells.get_or_unit(cell)),
            Arg::Computed(expression) => expression.value(cells),
        }
    }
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
    written: Vec<(Uuid, CellRef, bool)>,
    /// The bound return's cell, and whether the function returns an optional.
    ret: Option<(CellRef, bool)>,
    /// The `activated: bool` parameter the node leaves unbound.
    activated: Option<Uuid>,
    /// The function computed in place, for a leaf whose arguments all read
    /// cells and whose return is bound.
    inline: Option<Inline>,
}

/// What a node does when it ticks.
enum Op {
    Sequence,
    Fallback,
    Parallel,
    Inverter,
    Status(Status),
    SequenceStar(CellRef),
    FallbackStar(CellRef),
    Retry {
        bound: Option<Arg>,
        attempts: CellRef,
    },
    Timeout {
        seconds: Arg,
        t: Arg,
        started: CellRef,
    },
    IsTrue(Arg),
    Equal(Arg, Arg),
    /// `unpack`: its values, and the cells its bound ports write, by port
    /// index; `None` when the tree bound none.
    Unpack {
        values: Arg,
        outputs: Option<Vec<Option<CellRef>>>,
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
    cell: CellRef,
    seed: Value,
}

/// A behavior tree's main behavior, compiled.
pub struct CompiledTree {
    /// The tree-local cells.
    cells: Cells,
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
        let mut map = CellMap {
            cells: Cells::default(),
            locals: HashMap::new(),
        };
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
            let (op, reset) = Compiler {
                tree: &tree,
                node: &node,
                map: &mut map,
                inlining,
            }
            .compile(functions)?;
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
        let detached = DetachedProgram::new(&tree, &mut map, inlining)?;
        Ok(Self {
            cells: map.cells,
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
        let sinks = self.detached.tick_sinks(&mut self.cells, caller);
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
                self.cells.set(&reset.cell, reset.seed.clone());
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
            self.detached.pull(&pulls, &mut self.cells, caller)?;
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
                let mut current = match self.cells.get_or_unit(index) {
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
                self.cells.set(index, Value::U16(current));
                status
            }
            Op::Retry { bound, attempts } => {
                let [child] = children[..] else {
                    return Err(inconsistent(format!("retry {id} needs exactly one child")));
                };
                let bound = match bound {
                    Some(bound) => attempts_bound(&bound.value(&self.cells)?),
                    None => None,
                };
                let count = match self.cells.get_or_unit(attempts) {
                    Value::U32(attempts) => attempts,
                    _ => 0,
                };
                if bound == Some(0) {
                    self.cells.set(attempts, Value::U32(0));
                    return Ok(Status::Failure);
                }
                match self.tick_child(child, caller)? {
                    Status::Success => {
                        self.cells.set(attempts, Value::U32(0));
                        Status::Success
                    }
                    Status::Running => Status::Running,
                    Status::Failure => {
                        let count = count.saturating_add(1);
                        if bound.is_none_or(|bound| i64::from(count) < bound) {
                            self.cells.set(attempts, Value::U32(count));
                            Status::Running
                        } else {
                            self.cells.set(attempts, Value::U32(0));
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
                let limit = limit.value(&self.cells)?;
                let limit = seconds(&limit).ok_or_else(|| refuse(format!("seconds {limit:?}")))?;
                let now = t.value(&self.cells)?;
                let now_seconds = clock_seconds(&now)
                    .ok_or_else(|| refuse(format!("the clock t reads {now:?}")))?;
                let mut since = self.cells.get_or_unit(started);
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
                self.cells.set(
                    started,
                    if status == Status::Running {
                        since
                    } else {
                        Value::Unit
                    },
                );
                status
            }
            Op::IsTrue(value) => match value {
                // A bool read in place.
                Arg::Cell(CellRef::Local(at)) => match &self.cells.locals[*at as usize] {
                    Some(Value::Boolean(true)) => Status::Success,
                    Some(Value::Boolean(false)) => Status::Failure,
                    other => return Err(not_a_bool(id, other.clone().unwrap_or(Value::Unit))),
                },
                value => match value.value(&self.cells)? {
                    Value::Boolean(true) => Status::Success,
                    Value::Boolean(false) => Status::Failure,
                    other => return Err(not_a_bool(id, other)),
                },
            },
            Op::Equal(a, b) => {
                let a = a.value(&self.cells)?;
                let b = b.value(&self.cells)?;
                if a == b {
                    Status::Success
                } else {
                    Status::Failure
                }
            }
            Op::Unpack { values, outputs } => {
                let Some(outputs) = outputs else {
                    return Err(inconsistent(format!(
                        "Unpack node {id} has no bound outputs"
                    )));
                };
                match values.value(&self.cells)?.into_elements() {
                    Ok(values) if values.len() >= outputs.len() => {
                        for (cell, value) in outputs.iter().zip(values) {
                            if let Some(cell) = cell.as_ref().filter(|_| value != Value::Unit) {
                                self.cells.set(cell, value);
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
                scatter.write(keys.value(&self.cells)?, values.value(&self.cells)?)?
            }
            Op::Core {
                function,
                parameters,
            } => return self.tick_core(*function, parameters, id),
            Op::Leaf(leaf) => self.call_leaf(leaf, first, caller)?,
            Op::Missing(function) => {
                return Err(BehaviorTreeError::CallError(CallError::FunctionNotFound {
                    id: *function,
                }))
            }
        };
        Ok(status)
    }

    /// Tick a core string node over cells of its own: a tree-local cell's
    /// value lent to one and taken back after, a store key's slot itself.
    fn tick_core(
        &mut self,
        function: Uuid,
        parameters: &[(Uuid, Arg)],
        id: Uuid,
    ) -> Result<Status, BehaviorTreeError> {
        let mut cells: Vec<(Uuid, VariableCell, Option<u32>)> =
            Vec::with_capacity(parameters.len());
        for (parameter, source) in parameters {
            let cell = match source {
                Arg::Cell(CellRef::Local(at)) => (
                    VariableCell::Local(Rc::new(std::cell::RefCell::new(
                        self.cells.locals[*at as usize].clone(),
                    ))),
                    Some(*at),
                ),
                Arg::Cell(CellRef::Stored(slot)) => (VariableCell::Stored(slot.clone()), None),
                Arg::Computed(expression) => (
                    VariableCell::local_with(expression.value(&self.cells)?),
                    None,
                ),
            };
            cells.push((*parameter, cell.0, cell.1));
        }
        let status = core_nodes::tick_core_node(function, id, |parameter| {
            cells
                .iter()
                .find(|(id, _, _)| *id == parameter)
                .map(|(_, cell, _)| cell.clone())
                .ok_or_else(|| {
                    inconsistent(format!(
                        "node parameter {} was not found",
                        NodeParameterId {
                            node: id,
                            parameter
                        }
                    ))
                })
        });
        for (_, cell, local) in &cells {
            if let Some(at) = local {
                self.cells.locals[*at as usize] = cell.get();
            }
        }
        status?.ok_or_else(|| inconsistent(format!("node {id} is no core node")))
    }

    /// Call a module leaf: its arguments in its function's parameter order,
    /// then what it mutated and its return written back.
    fn call_leaf(
        &mut self,
        leaf: &Leaf,
        first: bool,
        caller: &mut dyn CallBridge,
    ) -> Result<Status, BehaviorTreeError> {
        // Inlined: its answer computed from the cells in place and written
        // to its bound return, as the call's would be, when the function
        // answers these values.
        if let (Some(inline), Some((ret, optional))) = (&leaf.inline, &leaf.ret) {
            let answer = {
                let mut owned: [Option<Value>; INLINED_ARGUMENTS] = Default::default();
                for (argument, owned) in leaf.arguments.iter().zip(owned.iter_mut()) {
                    if let Arg::Cell(CellRef::Stored(slot)) = &argument.source {
                        *owned = slot.get();
                    }
                }
                let mut lent: [Option<&Value>; INLINED_ARGUMENTS] = [None; INLINED_ARGUMENTS];
                for ((argument, owned), lent) in
                    leaf.arguments.iter().zip(owned.iter()).zip(lent.iter_mut())
                {
                    let value = match &argument.source {
                        Arg::Cell(CellRef::Local(at)) => self.cells.locals[*at as usize].as_ref(),
                        _ => owned.as_ref(),
                    };
                    *lent = Some(value.unwrap_or(&Value::Unit));
                }
                inline(&lent[..leaf.arguments.len()])
            };
            if let Some(answer) = answer {
                self.cells.write_back(ret, answer, *optional);
                return Ok(Status::Success);
            }
        }
        let mut args: Vec<(Uuid, Value)> = Vec::with_capacity(leaf.arguments.len() + 1);
        for argument in &leaf.arguments {
            let value = match &argument.source {
                Arg::Cell(cell) => self.cells.get(cell),
                Arg::Computed(expression) => {
                    Some(expression.value(&self.cells)?).filter(|value| *value != Value::Unit)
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
            self.cells.write_back(cell, *mutated.value, optional);
        }
        Ok(match &leaf.ret {
            Some((cell, optional)) => {
                self.cells.write_back(cell, result.ret, *optional);
                Status::Success
            }
            None => result.ret.try_into().unwrap_or(Status::Success),
        })
    }
}

fn inconsistent(message: String) -> BehaviorTreeError {
    BehaviorTreeError::InconsistentTreeError { message }
}

fn not_a_bool(node: Uuid, value: Value) -> BehaviorTreeError {
    inconsistent(format!("is_true {node}: {value:?} is not a bool"))
}

fn unsupported(node: &Node, what: &str) -> BehaviorTreeError {
    inconsistent(format!(
        "node {}: a compiled tree does not support {what}",
        node.id
    ))
}

/// Compiles one attached node, its cells given places in `map`.
struct Compiler<'a> {
    tree: &'a BehaviorTree,
    node: &'a Node,
    map: &'a mut CellMap,
    inlining: Option<&'a Inlining>,
}

impl Compiler<'_> {
    /// The cell of the node's argument for `parameter`.
    fn cell(&mut self, parameter: Uuid) -> Result<CellRef, BehaviorTreeError> {
        let id = NodeParameterId {
            node: self.node.id,
            parameter,
        };
        let cell = self
            .tree
            .node_arg_variables
            .get(&id)
            .ok_or_else(|| inconsistent(format!("node parameter {id} was not found")))?;
        Ok(self.map.of(cell))
    }

    /// Where a native reads `parameter`: a selection is computed, a call
    /// refused (no text or graph tree has one), anything else read from its
    /// cell.
    fn arg(&mut self, parameter: Uuid) -> Result<Arg, BehaviorTreeError> {
        let node = self.node;
        match node.arguments.get(&parameter) {
            Some(Expression::Call(_)) => Err(unsupported(node, "a call in an argument")),
            Some(expression @ Expression::Select { .. }) => {
                Ok(Arg::Computed(self.expression(expression)?))
            }
            Some(expression) => match self.tree.node_arg_variables.get(&NodeParameterId {
                node: node.id,
                parameter,
            }) {
                Some(cell) => Ok(Arg::Cell(self.map.of(cell))),
                None => Ok(Arg::Computed(self.expression(expression)?)),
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

    /// An expression compiled: what it reads given its place.
    fn expression(&mut self, expression: &Expression) -> Result<Expr, BehaviorTreeError> {
        compile_expression(self.tree, self.map, expression, self.node)
    }

    /// The node's op, and the state cell halting resets with its seed.
    fn compile(
        mut self,
        functions: &FunctionIndex,
    ) -> Result<(Op, Option<(CellRef, Value)>), BehaviorTreeError> {
        let node = self.node;
        let seed = || -> Result<Value, BehaviorTreeError> {
            crate::text::seed(node.function)
                .map(|(_, seed)| seed)
                .ok_or_else(|| inconsistent(format!("node {} has no seeded state", node.id)))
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
                let cell = self.cell(SEQ_STAR_CURRENT_INDEX_PARAM_ID)?;
                return Ok((Op::SequenceStar(cell.clone()), Some((cell, seed()?))));
            }
            FALLBACK_STAR_FUNCTION_ID => {
                let cell = self.cell(FALLBACK_STAR_CURRENT_INDEX_PARAM_ID)?;
                return Ok((Op::FallbackStar(cell.clone()), Some((cell, seed()?))));
            }
            RETRY_FUNCTION_ID => {
                let cell = self.cell(RETRY_ATTEMPTS_PARAM_ID)?;
                let bound = if node.arguments.contains_key(&RETRY_NUM_ATTEMPTS_PARAM_ID) {
                    Some(self.arg(RETRY_NUM_ATTEMPTS_PARAM_ID)?)
                } else {
                    None
                };
                return Ok((
                    Op::Retry {
                        bound,
                        attempts: cell.clone(),
                    },
                    Some((cell, seed()?)),
                ));
            }
            TIMEOUT_FUNCTION_ID => {
                let cell = self.cell(TIMEOUT_STARTED_PARAM_ID)?;
                return Ok((
                    Op::Timeout {
                        seconds: self.arg(TIMEOUT_SECONDS_PARAM_ID)?,
                        t: self.arg(TIMEOUT_T_PARAM_ID)?,
                        started: cell.clone(),
                    },
                    Some((cell, seed()?)),
                ));
            }
            IS_TRUE_FUNCTION_ID => Op::IsTrue(self.arg(IS_TRUE_VALUE_PARAM_ID)?),
            EQUAL_FUNCTION_ID => {
                Op::Equal(self.arg(EQUAL_A_PARAM_ID)?, self.arg(EQUAL_B_PARAM_ID)?)
            }
            UNPACK_FUNCTION_ID => Op::Unpack {
                values: self.arg(UNPACK_VALUES_PARAM_ID)?,
                outputs: match self.tree.outputs.get(&node.id) {
                    Some(crate::Outputs::Ports(ports)) => Some(
                        ports
                            .iter()
                            .map(|cell| cell.as_ref().map(|cell| self.map.of(cell)))
                            .collect(),
                    ),
                    _ => None,
                },
            },
            SCATTER_FUNCTION_ID => Op::Scatter {
                keys: self.arg(SCATTER_KEYS_PARAM_ID)?,
                values: self.arg(SCATTER_VALUES_PARAM_ID)?,
                outputs: self.tree.outputs.get(&node.id).cloned(),
            },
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
                            Arg::Computed(self.expression(expression)?)
                        }
                        _ => match self.tree.node_arg_variables.get(&NodeParameterId {
                            node: node.id,
                            parameter: parameter.id,
                        }) {
                            Some(cell) => Arg::Cell(self.map.of(cell)),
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
                            expression @ Expression::Select { .. } => {
                                if parameter == _RET_PARAM_ID {
                                    return Err(unsupported(node, "a selection bound to a return"));
                                }
                                Arg::Computed(self.expression(expression)?)
                            }
                            _ => {
                                let cell = self.cell(parameter)?;
                                if parameter == _RET_PARAM_ID {
                                    ret = Some((cell, signature.return_ty.is_option()));
                                    continue;
                                }
                                written.push((parameter, cell.clone(), optional));
                                Arg::Cell(cell)
                            }
                        };
                        arguments.push(LeafArg {
                            parameter,
                            source,
                            optional,
                        });
                    }
                    let activated = activated_parameter(node, signature);
                    // Inlined: a leaf whose return is bound, whose arguments
                    // all read cells, none of them optional, and that is not
                    // told its activation.
                    let inline = self.inlining.and_then(|inlining| {
                        if ret.is_none()
                            || activated.is_some()
                            || arguments.len() > INLINED_ARGUMENTS
                            || arguments.iter().any(|argument| {
                                argument.optional || !matches!(argument.source, Arg::Cell(_))
                            })
                        {
                            return None;
                        }
                        let parameters: Vec<Uuid> = arguments
                            .iter()
                            .map(|argument| argument.parameter)
                            .collect();
                        inlining(function, &parameters)
                    });
                    Op::Leaf(Box::new(Leaf {
                        module: module_function.module_id,
                        function,
                        arguments,
                        written,
                        ret,
                        activated,
                        inline,
                    }))
                }
            },
        };
        Ok((op, None))
    }
}

/// `expression` compiled: a literal, the cell a variable or another node's
/// argument names, or a selection out of one. A call, or a name the tree
/// does not have, is refused.
fn compile_expression(
    tree: &BehaviorTree,
    map: &mut CellMap,
    expression: &Expression,
    node: &Node,
) -> Result<Expr, BehaviorTreeError> {
    Ok(match expression {
        Expression::Value(value) => Expr::Const(value.clone()),
        Expression::Uuid(uuid) => Expr::Const(Value::ArrayU8(uuid.as_bytes().to_vec())),
        Expression::Variable(cell) => Expr::Cell(map.of(cell)),
        Expression::VariableId(variable) => {
            let variables = tree.variables.borrow();
            let cell = variables
                .get(variable)
                .ok_or_else(|| unsupported(node, &format!("the unknown variable {variable}")))?;
            Expr::Cell(map.of(cell))
        }
        Expression::NodeArgument(argument) => {
            let cell = tree
                .node_arg_variables
                .get(argument)
                .ok_or_else(|| unsupported(node, &format!("the unknown argument {argument}")))?;
            Expr::Cell(map.of(cell))
        }
        Expression::Select { source, path } => Expr::Select(
            Box::new(compile_expression(tree, map, source, node)?),
            path.clone(),
        ),
        Expression::Call(_) => return Err(unsupported(node, "a call in an argument")),
    })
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

/// The most arguments an inlined node passes.
const INLINED_ARGUMENTS: usize = 9;

/// An argument of a detached node: its parameter, whether it is optional,
/// and where its value comes from.
struct DetachedArg {
    parameter: Uuid,
    optional: bool,
    source: DetachedSource,
}

enum DetachedSource {
    /// The cell it reads, if any.
    Cell(Option<CellRef>),
    /// A selection, computed.
    Computed(Expr),
}

/// An output port of a detached node: the tree-local cell it writes, the
/// store key it publishes to after the tree ticks, and whether it writes an
/// optional back.
struct DetachedOutput {
    port: Uuid,
    cell: CellRef,
    publish: Option<CellRef>,
    optional: bool,
}

/// A detached node, compiled.
struct DetachedNode {
    id: Uuid,
    function: Uuid,
    module: Option<Uuid>,
    arguments: Vec<DetachedArg>,
    outputs: Vec<DetachedOutput>,
    reads: Box<[usize]>,
    cells_only: bool,
    rewrites: bool,
    sink: bool,
    inline: Option<Inline>,
}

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
    nodes: Vec<DetachedNode>,
    sinks: Vec<usize>,
    observed: Vec<usize>,
    caches: Vec<DetachedCache>,
    tick: u64,
    stack: Vec<(usize, usize)>,
}

impl DetachedProgram {
    fn new(
        tree: &BehaviorTree,
        map: &mut CellMap,
        inlining: Option<&Inlining>,
    ) -> Result<Self, BehaviorTreeError> {
        let lowered = std::mem::take(&mut *tree.detached.lowered.borrow_mut());
        let mut nodes = Vec::with_capacity(tree.detached.nodes.len());
        for (at, node) in tree.detached.nodes.iter().enumerate() {
            let mut arguments = Vec::with_capacity(lowered.arguments[at].len());
            for argument in &lowered.arguments[at] {
                arguments.push(DetachedArg {
                    parameter: argument.parameter,
                    optional: argument.optional,
                    source: match &argument.source {
                        detached::Source::Cell(cell) => {
                            DetachedSource::Cell(cell.as_ref().map(|cell| map.of(cell)))
                        }
                        detached::Source::Computed(expression) => DetachedSource::Computed(
                            compile_expression(tree, map, expression, node)?,
                        ),
                    },
                });
            }
            let outputs: Vec<DetachedOutput> = lowered.outputs[at]
                .iter()
                .map(|output| DetachedOutput {
                    port: output.port,
                    cell: map.of(&output.cell),
                    publish: output.publish.as_ref().map(|cell| map.of(cell)),
                    optional: output.optional,
                })
                .collect();
            // Inlined: a node whose arguments all read cells, none of them
            // optional, and that outputs its return alone.
            let inline = inlining.and_then(|inlining| {
                if !lowered.cells_only[at]
                    || outputs.len() != 1
                    || outputs[0].port != _RET_PARAM_ID
                    || arguments.len() > INLINED_ARGUMENTS
                    || arguments.iter().any(|argument| argument.optional)
                {
                    return None;
                }
                let parameters: Vec<Uuid> = arguments
                    .iter()
                    .map(|argument| argument.parameter)
                    .collect();
                inlining(node.function, &parameters)
            });
            nodes.push(DetachedNode {
                id: node.id,
                function: node.function,
                module: lowered.modules[at],
                arguments,
                outputs,
                reads: lowered.reads[at].clone().into_boxed_slice(),
                cells_only: lowered.cells_only[at],
                rewrites: lowered.rewrites[at],
                sink: lowered.sinks.contains(&at),
                inline,
            });
        }
        Ok(Self {
            caches: (0..nodes.len()).map(|_| DetachedCache::default()).collect(),
            nodes,
            sinks: lowered.sinks,
            observed: lowered.observed,
            tick: 0,
            stack: Vec::new(),
        })
    }

    fn pull(
        &mut self,
        nodes: &[usize],
        cells: &mut Cells,
        caller: &mut dyn CallBridge,
    ) -> Result<(), BehaviorTreeError> {
        for &at in nodes {
            self.bring_up_to_date(at, cells, caller)?;
        }
        Ok(())
    }

    fn tick_sinks(
        &mut self,
        cells: &mut Cells,
        caller: &mut dyn CallBridge,
    ) -> Result<(), BehaviorTreeError> {
        let mut failure = None;
        for i in 0..self.sinks.len() {
            let at = self.sinks[i];
            if let Err(error) = self.bring_up_to_date(at, cells, caller) {
                failure.get_or_insert(error);
            }
        }
        for &at in &self.sinks {
            if self.caches[at].failed.is_some() {
                continue;
            }
            for output in &self.nodes[at].outputs {
                let value = self.caches[at]
                    .outputs
                    .iter()
                    .find(|(port, _)| *port == output.port)
                    .map(|(_, value)| value);
                if let (Some(key), Some(value)) = (&output.publish, value) {
                    cells.write_back(key, value.clone(), output.optional);
                }
            }
        }
        for i in 0..self.observed.len() {
            let at = self.observed[i];
            if let Err(error) = self.bring_up_to_date(at, cells, caller) {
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
                message: format!(
                    "detached node {} failed this tick: {why}",
                    self.nodes[at].id
                ),
            })),
        })
    }

    fn bring_up_to_date(
        &mut self,
        at: usize,
        cells: &mut Cells,
        caller: &mut dyn CallBridge,
    ) -> Result<(), BehaviorTreeError> {
        if let Some(outcome) = self.this_tick(at) {
            return outcome;
        }
        let mut stack = std::mem::take(&mut self.stack);
        stack.clear();
        stack.push((at, 0));
        let outcome = self.bring_up(&mut stack, cells, caller);
        self.stack = stack;
        outcome
    }

    fn bring_up(
        &mut self,
        stack: &mut Vec<(usize, usize)>,
        cells: &mut Cells,
        caller: &mut dyn CallBridge,
    ) -> Result<(), BehaviorTreeError> {
        while let Some((node, next)) = stack.last_mut() {
            let node = *node;
            let failure = if let Some(read) = self.nodes[node].reads.get(*next).copied() {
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
                match self.evaluate(node, cells, caller) {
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
        cells: &mut Cells,
        caller: &mut dyn CallBridge,
    ) -> Result<(), BehaviorTreeError> {
        let node = &self.nodes[at];
        // Inlined: computed from the cells in place, when the function
        // answers these values; the cache then holds no arguments, so a
        // later call compares with none.
        if let Some(inline) = &node.inline {
            let answer = {
                // Each argument read in place: a tree-local cell's value
                // borrowed, a store key's copied out. An absent value passes
                // `()`, as to a parameter that is not optional.
                let mut owned: [Option<Value>; INLINED_ARGUMENTS] = Default::default();
                for (argument, owned) in node.arguments.iter().zip(owned.iter_mut()) {
                    if let DetachedSource::Cell(Some(CellRef::Stored(slot))) = &argument.source {
                        *owned = slot.get();
                    }
                }
                let mut lent: [Option<&Value>; INLINED_ARGUMENTS] = [None; INLINED_ARGUMENTS];
                for ((argument, owned), lent) in
                    node.arguments.iter().zip(owned.iter()).zip(lent.iter_mut())
                {
                    let value = match &argument.source {
                        DetachedSource::Cell(Some(CellRef::Local(at))) => {
                            cells.locals[*at as usize].as_ref()
                        }
                        _ => owned.as_ref(),
                    };
                    *lent = Some(value.unwrap_or(&Value::Unit));
                }
                inline(&lent[..node.arguments.len()])
            };
            if let Some(ret) = answer {
                let output = &node.outputs[0];
                let cache = &mut self.caches[at];
                cache.arguments = None;
                if node.sink {
                    cache.outputs.clear();
                    cache.outputs.push((_RET_PARAM_ID, ret.clone()));
                }
                cells.write_back(&output.cell, ret, output.optional);
                return Ok(());
            }
        }
        for output in &node.outputs {
            if let (true, Some(key)) = (output.port != _RET_PARAM_ID, &output.publish) {
                let value = cells.get(key);
                cells.set_opt(&output.cell, value);
            }
        }
        let mut known_changed = false;
        if node.cells_only {
            let unchanged = match &self.caches[at].arguments {
                Some(cached) => {
                    let unchanged = cached.len() == node.arguments.len()
                        && node.arguments.iter().zip(cached).all(|(argument, cached)| {
                            let DetachedSource::Cell(cell) = &argument.source else {
                                return false;
                            };
                            cells.holds_argument(cell.as_ref(), cached, argument.optional)
                        });
                    known_changed = !unchanged;
                    unchanged
                }
                None => false,
            };
            if unchanged {
                if node.rewrites {
                    self.rewrite(at, cells);
                }
                return Ok(());
            }
        }
        let mut values = Vec::with_capacity(node.arguments.len());
        for argument in &node.arguments {
            let value = match &argument.source {
                DetachedSource::Computed(expression) => {
                    Some(expression.value(cells)?).filter(|value| *value != Value::Unit)
                }
                DetachedSource::Cell(cell) => cell.as_ref().and_then(|cell| cells.get(cell)),
            };
            values.push(argument_value(value, argument.optional));
        }
        let changed = known_changed || self.caches[at].arguments.as_ref() != Some(&values);
        if !changed {
            if node.rewrites {
                self.rewrite(at, cells);
            }
            return Ok(());
        }
        let module_id =
            node.module
                .ok_or(BehaviorTreeError::CallError(CallError::FunctionNotFound {
                    id: node.function,
                }))?;
        let args: Vec<(Uuid, &Value)> = node
            .arguments
            .iter()
            .zip(&values)
            .map(|(argument, value)| (argument.parameter, value))
            .collect();
        let result = caller
            .arora_call_borrowed(Some(module_id), node.function, &args)
            .map_err(BehaviorTreeError::CallError)?;
        let mut results: Vec<(Uuid, Value)> =
            Vec::with_capacity(node.outputs.len().max(1 + result.mutated.len()));
        if node.outputs.len() > 1 {
            for (argument, value) in node.arguments.iter().zip(&values) {
                if node
                    .outputs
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
        for output in &node.outputs {
            if let Some((_, value)) = results.iter().find(|(port, _)| *port == output.port) {
                cells.write_back(&output.cell, value.clone(), output.optional);
            }
        }
        let cache = &mut self.caches[at];
        cache.arguments = Some(values);
        cache.outputs = results;
        Ok(())
    }

    fn rewrite(&self, at: usize, cells: &mut Cells) {
        for output in &self.nodes[at].outputs {
            if let Some((_, value)) = self.caches[at]
                .outputs
                .iter()
                .find(|(port, _)| *port == output.port)
            {
                cells.write_back(&output.cell, value.clone(), output.optional);
            }
        }
    }
}

pub mod codegen;

/// What code generated by [`codegen`] calls: the interpreter's own helpers,
/// so a generated tree reads, writes and fails as the interpreter does. Not
/// for hand-written code: its shape follows the generator's.
#[doc(hidden)]
pub mod rt {
    use std::rc::Rc;

    use arora_behavior::graph::Graph;
    pub use arora_behavior::Status;
    use arora_behavior::{
        BehaviorContext, BehaviorError, BehaviorInterpreter, BehaviorStatus, LoadedBehavior,
    };
    pub use arora_types::call::CallBridge;
    use arora_types::call::CallError;
    use arora_types::data::StateChange;
    pub use arora_types::data::{DataStore, Key, Slot};
    pub use arora_types::value::Value;
    pub use uuid::Uuid;

    pub use crate::error::BehaviorTreeError as Error;
    use crate::variable::VariableCell;

    pub const UNIT: Value = Value::Unit;

    /// A status as a tick records it: 1 success, 2 failure, 3 running.
    #[inline(always)]
    pub fn code(status: &Result<Status, Error>) -> u8 {
        match status {
            Ok(Status::Success) => 1,
            Ok(Status::Running) => 3,
            Ok(Status::Failure) | Err(_) => 2,
        }
    }

    /// A status as a tick records it, the error parked elsewhere.
    #[inline(always)]
    pub fn code_of(status: Result<Status, ()>) -> u8 {
        match status {
            Ok(Status::Success) => 1,
            Ok(Status::Running) => 3,
            Ok(Status::Failure) | Err(()) => 2,
        }
    }

    /// A child's error as its parent hands it on. Handing it on again
    /// changes nothing: a call error stays as it is.
    #[cold]
    pub fn wrap(error: Error) -> Error {
        Error::CallError(error.into())
    }

    pub fn inconsistent(message: String) -> Error {
        Error::InconsistentTreeError { message }
    }

    pub fn not_a_bool(node: Uuid, value: Value) -> Error {
        inconsistent(format!("is_true {node}: {value:?} is not a bool"))
    }

    pub fn function_not_found(id: Uuid) -> Error {
        Error::CallError(CallError::FunctionNotFound { id })
    }

    pub fn call_error(error: CallError) -> Error {
        Error::CallError(error)
    }

    pub fn unknown_mutation(id: Uuid) -> Error {
        Error::InternalError {
            message: format!("mutated parameter {id} does not correspond to any local variable"),
        }
    }

    pub fn failed_this_tick(node: Uuid, why: &str) -> Error {
        Error::CallError(CallError::Generic {
            message: format!("detached node {node} failed this tick: {why}"),
        })
    }

    #[inline]
    pub fn argument_value(value: Option<Value>, optional: bool) -> Value {
        crate::argument_value(value, optional)
    }

    /// As [`write_back`](crate::write_back) writes a tree-local cell.
    #[inline]
    pub fn write_back_local(cell: &mut Option<Value>, value: Value, optional: bool) {
        match value {
            Value::Option(Some(value)) if optional => *cell = Some(*value),
            Value::Option(None) if optional => {
                if cell.is_some() {
                    *cell = None;
                }
            }
            value => *cell = Some(value),
        }
    }

    /// As [`write_back`](crate::write_back) writes a store key.
    pub fn write_back_slot(slot: &dyn Slot, value: Value, optional: bool) {
        match value {
            Value::Option(Some(value)) if optional => {
                let _ = slot.set(Some(*value));
            }
            Value::Option(None) if optional => {
                if slot.get().is_some() {
                    let _ = slot.set(None);
                }
            }
            value => {
                let _ = slot.set(Some(value));
            }
        }
    }

    /// As the detached cache compares a cell with a call's argument.
    #[inline]
    pub fn holds(value: Option<&Value>, cached: &Value, optional: bool) -> bool {
        match value {
            Some(value @ Value::Option(_)) => cached == value,
            Some(value) if optional => {
                matches!(cached, Value::Option(Some(inner)) if **inner == *value)
            }
            Some(value) => cached == value,
            None if optional => matches!(cached, Value::Option(None)),
            None => matches!(cached, Value::Unit),
        }
    }

    pub fn select(path: &str, value: &Value) -> Result<Value, Error> {
        crate::select(&Key::from(path), value)
    }

    pub fn seconds(value: &Value) -> Option<f64> {
        crate::seconds(value)
    }

    pub fn clock_seconds(value: &Value) -> Option<f64> {
        crate::clock_seconds(value)
    }

    pub fn attempts_bound(value: &Value) -> Option<i64> {
        crate::attempts_bound(value)
    }

    /// A tree-local cell lent to a core node as a cell of its own.
    pub fn lend(value: &Option<Value>) -> VariableCell {
        VariableCell::Local(Rc::new(std::cell::RefCell::new(value.clone())))
    }

    pub fn stored(slot: &Rc<dyn Slot>) -> VariableCell {
        VariableCell::Stored(slot.clone())
    }

    pub fn local_with(value: Value) -> VariableCell {
        VariableCell::local_with(value)
    }

    /// Tick the core string node `function` over its parameters' cells.
    pub fn tick_core(
        function: Uuid,
        node: Uuid,
        cells: &[(Uuid, VariableCell)],
    ) -> Result<Status, Error> {
        crate::core_nodes::tick_core_node(function, node, |parameter| {
            cells
                .iter()
                .find(|(id, _)| *id == parameter)
                .map(|(_, cell)| cell.clone())
                .ok_or_else(|| {
                    inconsistent(format!(
                        "node parameter {} was not found",
                        crate::schema::NodeParameterId { node, parameter }
                    ))
                })
        })?
        .ok_or_else(|| inconsistent(format!("node {node} is no core node")))
    }

    pub fn cell_value(cell: &VariableCell) -> Option<Value> {
        cell.get()
    }

    /// Values the generator wrote down as YAML.
    pub fn values(yaml: &str) -> Vec<Option<Value>> {
        yaml_serde::from_str(yaml).expect("the generated values read back")
    }

    /// A cell of a generated tree: a tree-local cell by its place, or a store
    /// key by its place among the keys the tree resolves.
    #[derive(Clone, Copy, Debug)]
    pub enum C {
        L(u32),
        S(u32),
    }

    /// A generated tree's cells.
    pub struct Cells {
        pub l: Vec<Option<Value>>,
        pub s: Vec<Rc<dyn Slot>>,
        /// The constants the tree reads.
        pub k: Vec<Option<Value>>,
    }

    impl Cells {
        #[inline]
        pub fn get(&self, cell: C) -> Option<Value> {
            match cell {
                C::L(at) => self.l[at as usize].clone(),
                C::S(at) => self.s[at as usize].get(),
            }
        }

        #[inline]
        pub fn set_opt(&mut self, cell: C, value: Option<Value>) {
            match cell {
                C::L(at) => self.l[at as usize] = value,
                C::S(at) => {
                    let _ = self.s[at as usize].set(value);
                }
            }
        }

        #[inline]
        pub fn write_back(&mut self, cell: C, value: Value, optional: bool) {
            match cell {
                C::L(at) => write_back_local(&mut self.l[at as usize], value, optional),
                C::S(at) => write_back_slot(&*self.s[at as usize], value, optional),
            }
        }

        fn holds(&self, cell: Option<C>, cached: &Value, optional: bool) -> bool {
            match cell {
                Some(C::L(at)) => holds(self.l[at as usize].as_ref(), cached, optional),
                Some(C::S(at)) => holds(self.s[at as usize].get().as_ref(), cached, optional),
                None => holds(None, cached, optional),
            }
        }
    }

    /// An expression computed at each read, as the interpreter computes it.
    pub enum E {
        /// A constant, by its place.
        K(u32),
        C(C),
        Select(&'static E, &'static str),
    }

    impl E {
        pub fn value(&self, cells: &Cells) -> Result<Value, Error> {
            match self {
                E::K(at) => Ok(cells.k[*at as usize].clone().unwrap_or(Value::Unit)),
                E::C(cell) => Ok(cells.get(*cell).unwrap_or(Value::Unit)),
                E::Select(source, path) => select(path, &source.value(cells)?),
            }
        }
    }

    /// Where an argument's value comes from.
    pub enum Src {
        /// No cell: absent.
        None,
        C(C),
        /// A selection, computed: an absent value if `()`.
        E(E),
    }

    pub struct Arg {
        pub parameter: Uuid,
        pub optional: bool,
        pub source: Src,
    }

    impl Arg {
        fn value(&self, cells: &Cells) -> Result<Value, Error> {
            let value = match &self.source {
                Src::None => None,
                Src::C(cell) => cells.get(*cell),
                Src::E(expression) => {
                    Some(expression.value(cells)?).filter(|value| *value != Value::Unit)
                }
            };
            Ok(argument_value(value, self.optional))
        }
    }

    /// An output port of a detached node.
    pub struct Out {
        pub port: Uuid,
        pub cell: C,
        pub publish: Option<C>,
        pub optional: bool,
    }

    /// A function a generated tree computes in place: the answer to a
    /// node's argument values, or `None` when its call must answer them.
    pub type InlineFn = fn(&[Option<&Value>]) -> Option<Value>;

    /// A detached node, as its generated tree describes it.
    pub struct Detached {
        pub id: Uuid,
        pub function: Uuid,
        pub module: Option<Uuid>,
        pub arguments: &'static [Arg],
        pub outputs: &'static [Out],
        pub reads: &'static [u32],
        pub cells_only: bool,
        pub rewrites: bool,
        /// Whether it is a sink, whose cache keeps what it publishes.
        pub sink: bool,
        /// Its function computed in place, for a node whose arguments all
        /// read cells, none optional, and that outputs its return alone.
        pub inline: Option<InlineFn>,
    }

    /// A module leaf, as its generated tree describes it.
    pub struct Leaf {
        /// The node, by its place in the tree.
        pub node: u32,
        /// The detached nodes it brings up to date before it ticks.
        pub pulls: &'static [u32],
        pub module: Uuid,
        pub function: Uuid,
        pub arguments: &'static [Arg],
        pub written: &'static [(Uuid, C, bool)],
        pub ret: Option<(C, bool)>,
        pub activated: Option<Uuid>,
        /// Its function computed in place, for a leaf whose return is
        /// bound, whose arguments all read cells, none optional, and that
        /// is not told its activation.
        pub inline: Option<InlineFn>,
    }

    /// `inline` of the values of `arguments`, all of them cells: a
    /// tree-local cell's lent, a store key's copied out, an absent one `()`.
    #[inline]
    fn compute(cells: &Cells, arguments: &[Arg], inline: InlineFn) -> Option<Value> {
        const NONE: Option<Value> = None;
        let mut owned = [NONE; 9];
        for (argument, owned) in arguments.iter().zip(owned.iter_mut()) {
            if let Src::C(C::S(at)) = argument.source {
                *owned = cells.s[at as usize].get();
            }
        }
        let mut lent: [Option<&Value>; 9] = [None; 9];
        for ((argument, owned), lent) in arguments.iter().zip(&owned).zip(lent.iter_mut()) {
            let value = match argument.source {
                Src::C(C::L(at)) => cells.l[at as usize].as_ref(),
                _ => owned.as_ref(),
            };
            *lent = Some(value.unwrap_or(&UNIT));
        }
        inline(&lent[..arguments.len()])
    }

    /// The node halting resets, its state cell, and the constant it resets
    /// to.
    pub struct Reset {
        pub node: u32,
        pub cell: C,
        pub seed: u32,
    }

    /// Evaluate the detached node `node` as the interpreter does: computed
    /// in place when its function answers its values, called when its
    /// arguments changed otherwise.
    pub fn evaluate(
        cells: &mut Cells,
        cache: &mut Cache,
        node: &Detached,
        caller: &mut dyn CallBridge,
    ) -> Result<(), Error> {
        if let Some(inline) = node.inline {
            if let Some(answer) = compute(cells, node.arguments, inline) {
                // The cache keeps no arguments: a later call compares with
                // none.
                cache.arguments = None;
                if node.sink {
                    cache.outputs.clear();
                    cache
                        .outputs
                        .push((crate::schema::_RET_PARAM_ID, answer.clone()));
                }
                let output = &node.outputs[0];
                cells.write_back(output.cell, answer, output.optional);
                return Ok(());
            }
        }
        call_detached(cells, cache, node, caller)
    }

    /// The general evaluation: the node's function called when its
    /// arguments changed.
    #[inline(never)]
    fn call_detached(
        cells: &mut Cells,
        cache: &mut Cache,
        node: &Detached,
        caller: &mut dyn CallBridge,
    ) -> Result<(), Error> {
        for output in node.outputs {
            if let (true, Some(key)) = (output.port != crate::schema::_RET_PARAM_ID, output.publish)
            {
                let value = cells.get(key);
                cells.set_opt(output.cell, value);
            }
        }
        let mut known_changed = false;
        if node.cells_only {
            let unchanged = match &cache.arguments {
                Some(cached) => {
                    let unchanged = cached.len() == node.arguments.len()
                        && node.arguments.iter().zip(cached).all(|(argument, cached)| {
                            let cell = match argument.source {
                                Src::C(cell) => Some(cell),
                                _ => None,
                            };
                            cells.holds(cell, cached, argument.optional)
                        });
                    known_changed = !unchanged;
                    unchanged
                }
                None => false,
            };
            if unchanged {
                if node.rewrites {
                    rewrite(cells, cache, node);
                }
                return Ok(());
            }
        }
        let mut values = Vec::with_capacity(node.arguments.len());
        for argument in node.arguments {
            values.push(argument.value(cells)?);
        }
        let changed = known_changed || cache.arguments.as_ref() != Some(&values);
        if !changed {
            if node.rewrites {
                rewrite(cells, cache, node);
            }
            return Ok(());
        }
        let module = node
            .module
            .ok_or_else(|| function_not_found(node.function))?;
        let args: Vec<(Uuid, &Value)> = node
            .arguments
            .iter()
            .zip(&values)
            .map(|(argument, value)| (argument.parameter, value))
            .collect();
        let result = caller
            .arora_call_borrowed(Some(module), node.function, &args)
            .map_err(call_error)?;
        drop(args);
        let mut results: Vec<(Uuid, Value)> =
            Vec::with_capacity(node.outputs.len().max(1 + result.mutated.len()));
        if node.outputs.len() > 1 {
            for (argument, value) in node.arguments.iter().zip(&values) {
                if node
                    .outputs
                    .iter()
                    .any(|output| output.port == argument.parameter)
                {
                    results.push((argument.parameter, value.clone()));
                }
            }
        }
        results.push((crate::schema::_RET_PARAM_ID, result.ret));
        for mutated in result.mutated {
            match results.iter_mut().find(|(port, _)| *port == mutated.id) {
                Some((_, value)) => *value = *mutated.value,
                None => results.push((mutated.id, *mutated.value)),
            }
        }
        for output in node.outputs {
            if let Some((_, value)) = results.iter().find(|(port, _)| *port == output.port) {
                cells.write_back(output.cell, value.clone(), output.optional);
            }
        }
        cache.arguments = Some(values);
        cache.outputs = results;
        Ok(())
    }

    fn rewrite(cells: &mut Cells, cache: &Cache, node: &Detached) {
        for output in node.outputs {
            if let Some((_, value)) = cache.outputs.iter().find(|(port, _)| *port == output.port) {
                cells.write_back(output.cell, value.clone(), output.optional);
            }
        }
    }

    /// Publish a sink's cached outputs to their store keys.
    pub fn publish(cells: &mut Cells, cache: &Cache, node: &Detached) {
        if cache.failed.is_some() {
            return;
        }
        for output in node.outputs {
            let Some(key) = output.publish else {
                continue;
            };
            if let Some((_, value)) = cache.outputs.iter().find(|(port, _)| *port == output.port) {
                cells.write_back(key, value.clone(), output.optional);
            }
        }
    }

    /// Tick a module leaf as the interpreter does: computed in place when
    /// its function answers its values, called otherwise, its arguments in
    /// order, then what it mutated and its return written back.
    #[inline(never)]
    pub fn call_leaf(
        cells: &mut Cells,
        leaf: &Leaf,
        first: bool,
        caller: &mut dyn CallBridge,
    ) -> Result<Status, Error> {
        if let (Some(inline), Some((ret, optional))) = (leaf.inline, leaf.ret) {
            if let Some(answer) = compute(cells, leaf.arguments, inline) {
                cells.write_back(ret, answer, optional);
                return Ok(Status::Success);
            }
        }
        call_module(cells, leaf, first, caller)
    }

    #[inline(never)]
    fn call_module(
        cells: &mut Cells,
        leaf: &Leaf,
        first: bool,
        caller: &mut dyn CallBridge,
    ) -> Result<Status, Error> {
        let mut args: Vec<(Uuid, Value)> = Vec::with_capacity(leaf.arguments.len() + 1);
        for argument in leaf.arguments {
            args.push((argument.parameter, argument.value(cells)?));
        }
        if let Some(parameter) = leaf.activated {
            args.push((parameter, Value::Boolean(first)));
        }
        let result = caller
            .arora_call_values(Some(leaf.module), leaf.function, args)
            .map_err(call_error)?;
        for mutated in result.mutated {
            if leaf.arguments.iter().any(|argument| {
                argument.parameter == mutated.id && matches!(argument.source, Src::E(_))
            }) {
                continue;
            }
            let (cell, optional) = leaf
                .written
                .iter()
                .find(|(id, _, _)| *id == mutated.id)
                .map(|(_, cell, optional)| (*cell, *optional))
                .ok_or_else(|| unknown_mutation(mutated.id))?;
            cells.write_back(cell, *mutated.value, optional);
        }
        Ok(match leaf.ret {
            Some((cell, optional)) => {
                cells.write_back(cell, result.ret, optional);
                Status::Success
            }
            None => Status::try_from(result.ret).unwrap_or(Status::Success),
        })
    }

    /// The nodes active after a tick, and the reset of the halted ones, in
    /// id order: what ends a generated tree's tick.
    pub fn end_tick(
        cells: &mut Cells,
        active: &mut [bool],
        ticked: &mut [u8],
        parents: &[u32],
        resets: &[Reset],
    ) {
        let mut now = vec![false; active.len()];
        for at in 0..active.len() {
            now[at] = ticked[at] == 3 && (at == 0 || now[parents[at] as usize]);
        }
        for reset in resets {
            let at = reset.node as usize;
            if (active[at] || ticked[at] == 3) && !now[at] {
                let seed = cells.k[reset.seed as usize].clone();
                cells.set_opt(reset.cell, seed);
            }
        }
        active.copy_from_slice(&now);
        ticked.iter_mut().for_each(|status| *status = 0);
    }

    pub fn needs_one_child(what: &str, node: Uuid) -> Error {
        inconsistent(format!("{what} {node} needs exactly one child"))
    }

    pub fn timeout_seconds(node: Uuid, limit: &Value) -> Error {
        inconsistent(format!("timeout {node}: seconds {limit:?}"))
    }

    pub fn timeout_clock(node: Uuid, now: &Value) -> Error {
        inconsistent(format!("timeout {node}: the clock t reads {now:?}"))
    }

    pub fn no_outputs(node: Uuid) -> Error {
        inconsistent(format!("Unpack node {node} has no bound outputs"))
    }

    /// A detached node's cache, as the interpreter keeps it.
    #[derive(Default)]
    pub struct Cache {
        pub tick: u64,
        pub arguments: Option<Vec<Value>>,
        pub outputs: Vec<(Uuid, Value)>,
        pub failed: Option<String>,
    }

    /// A generated tree.
    pub trait Program {
        /// The tree's store keys resolved in `store`.
        fn new(store: &dyn DataStore) -> Self;
        /// One tick, as the interpreter ticks the tree's main behavior.
        fn tick(&mut self, caller: &mut dyn CallBridge) -> Result<Status, Error>;
        /// The graph the tree was generated from, as YAML.
        fn graph() -> &'static str;
    }

    /// A device's behavior run as a generated tree: it loads the graph it
    /// was generated from and only that one, writes the behavior's revision
    /// as the tree interpreter does, hosts no task run and takes no edit.
    pub struct Interpreter<P: Program> {
        graph: Graph,
        program: Option<P>,
        loaded: bool,
        revision: u64,
        written_revision: Option<u64>,
    }

    impl<P: Program> Default for Interpreter<P> {
        fn default() -> Self {
            Self {
                graph: yaml_serde::from_str(P::graph()).expect("the generated graph reads back"),
                program: None,
                loaded: false,
                revision: 0,
                written_revision: None,
            }
        }
    }

    fn behavior_error(message: String) -> BehaviorError {
        BehaviorError { message }
    }

    impl<P: Program> BehaviorInterpreter for Interpreter<P> {
        fn prepare(&mut self, ctx: &mut BehaviorContext) -> Result<(), BehaviorError> {
            if self.loaded && self.program.is_none() {
                self.program = Some(P::new(ctx.store));
            }
            Ok(())
        }

        fn tick(&mut self, ctx: &mut BehaviorContext) -> Result<BehaviorStatus, BehaviorError> {
            if self.written_revision != Some(self.revision) {
                ctx.store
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
            }
            self.prepare(ctx)?;
            if let Some(program) = &mut self.program {
                program
                    .tick(ctx.call_bridge)
                    .map_err(|e| behavior_error(format!("behavior tree: {e:?}")))?;
            }
            Ok(BehaviorStatus::Running)
        }

        fn load(&mut self, graph: Graph) -> Result<(), BehaviorError> {
            if graph != self.graph {
                return Err(behavior_error(
                    "this device runs a generated behavior: it loads that behavior only"
                        .to_string(),
                ));
            }
            if !self.loaded {
                self.revision += 1;
                self.loaded = true;
            }
            Ok(())
        }

        fn read(&self) -> Result<LoadedBehavior, BehaviorError> {
            Ok(LoadedBehavior {
                revision: self.revision,
                graph: if self.loaded {
                    self.graph.clone()
                } else {
                    Graph::default()
                },
            })
        }
    }
}
