//! A behavior tree generated as Rust, ahead of time, from its text: what a
//! [`CompiledTree`](super::CompiledTree) holds as data, written as code. Each
//! node is a function of its own, its children, arguments, detached reads and
//! write-backs spelled out in it; the tree's tree-local cells are side by side
//! in one array and its store keys resolved once, by name, when it starts. A
//! tick of the generated tree does what a tick of the interpreter does, to the
//! same store writes in the same order.
//!
//! A device crate generates its behavior from its `build.rs`, against the
//! function index of the modules it is built with, and includes the code with
//! [`include_behavior!`](crate::include_behavior):
//!
//! ```ignore
//! // build.rs
//! let source = std::fs::read_to_string("behaviors/nao.bt")?;
//! let code = arora_behavior_tree::compiled::codegen::generate(&source, &index, &options)?;
//! std::fs::write(out_dir.join("nao.rs"), code)?;
//!
//! // src/lib.rs
//! arora_behavior_tree::include_behavior!("nao");
//! let interpreter = arora_behavior_tree::compiled::rt::Interpreter::<Nao>::default();
//! ```
//!
//! Module functions are called through the device's engine, as the
//! interpreter calls them; a function [`Options::inlining`] names is computed
//! in place, from a constant the generator writes.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::rc::Rc;

use arora_behavior::{FunctionIndex, Status};
use arora_types::data::{DataError, Slot};
use arora_types::value::Value;
use uuid::Uuid;

use super::{Arg, CellRef, CompiledTree, DetachedSource, Expr, Leaf, Op, INLINED_ARGUMENTS};
use crate::error::BehaviorTreeError;
use crate::schema::_RET_PARAM_ID;
use crate::variable::VariableCell;

/// What a generated tree computes in place rather than calls: for a function
/// and the parameters a node passes, in order, a constant expression of a
/// value with a method `eval(&self, &[Option<&Value>]) -> Option<Value>`
/// answering as the call does, to the bit, or saying it does not.
pub type CodeInlining = Rc<dyn Fn(Uuid, &[Uuid]) -> Option<String>>;

/// How a tree is generated.
#[derive(Clone)]
pub struct Options {
    /// The name of the generated type.
    pub name: String,
    /// The functions computed in place.
    pub inlining: Option<CodeInlining>,
}

/// The Rust of the tree `source` says, its functions found in `functions`:
/// a type named [`Options::name`] implementing
/// [`rt::Program`](super::rt::Program). A text with an error, or a tree the
/// generator does not support (a task-run node, `scatter`), is refused.
pub fn generate(
    source: &str,
    functions: &FunctionIndex,
    options: &Options,
) -> Result<String, BehaviorTreeError> {
    let graph = crate::text::load(source, functions)?;
    let resolver = |_: &str| Some(Box::new(Unbound) as Box<dyn Slot>);
    let tree = crate::graph::build_behavior_tree(&graph, &resolver)?;
    // The key each store cell is, by the cell's identity.
    let mut keys: HashMap<usize, String> = HashMap::new();
    {
        let variables = tree.variables.borrow();
        for (id, cell) in variables.iter() {
            if let (VariableCell::Stored(slot), Some(name)) = (cell, tree.variable_names.get(id)) {
                keys.insert(Rc::as_ptr(slot) as *const () as usize, name.clone());
            }
        }
    }
    let compiled = CompiledTree::compile(tree, functions, None)?;
    let graph_yaml =
        yaml_serde::to_string(&graph).map_err(|e| BehaviorTreeError::InternalError {
            message: format!("the graph does not write as YAML: {e}"),
        })?;
    let mut writer = Writer {
        compiled: &compiled,
        options,
        keys,
        slots: Vec::new(),
        slot_of: HashMap::new(),
        constants: Vec::new(),
        code: String::new(),
    };
    writer.write(&graph_yaml)?;
    Ok(writer.code)
}

/// A store cell while the tree is generated: no store behind it.
struct Unbound;

impl Slot for Unbound {
    fn get(&self) -> Option<Value> {
        None
    }

    fn set(&self, _: Option<Value>) -> Result<(), DataError> {
        Ok(())
    }
}

struct Writer<'a> {
    compiled: &'a CompiledTree,
    options: &'a Options,
    /// Store cells by identity: their key.
    keys: HashMap<usize, String>,
    /// The keys the code resolves, by place.
    slots: Vec<String>,
    slot_of: HashMap<String, usize>,
    /// The constants the code reads, by place.
    constants: Vec<Option<Value>>,
    code: String,
}

fn unsupported(what: &str) -> BehaviorTreeError {
    BehaviorTreeError::InconsistentTreeError {
        message: format!("a generated tree does not support {what}"),
    }
}

fn uuid(id: Uuid) -> String {
    format!("rt::Uuid::from_u128(0x{:032x})", id.as_u128())
}

fn status(status: Status) -> &'static str {
    match status {
        Status::Success => "rt::Status::Success",
        Status::Failure => "rt::Status::Failure",
        Status::Running => "rt::Status::Running",
    }
}

/// A raw string literal holding `text`.
fn raw(text: &str) -> String {
    let mut hashes = String::from("#");
    while text.contains(&format!("\"{hashes}")) {
        hashes.push('#');
    }
    format!("r{hashes}\"{text}\"{hashes}")
}

impl Writer<'_> {
    fn slot(&mut self, cell: &Rc<dyn Slot>) -> Result<usize, BehaviorTreeError> {
        let name = self
            .keys
            .get(&(Rc::as_ptr(cell) as *const () as usize))
            .cloned()
            .ok_or_else(|| unsupported("a store cell no key names"))?;
        Ok(*self.slot_of.entry(name.clone()).or_insert_with(|| {
            self.slots.push(name);
            self.slots.len() - 1
        }))
    }

    fn constant(&mut self, value: &Value) -> usize {
        self.constants.push(Some(value.clone()));
        self.constants.len() - 1
    }

    /// The cell's value, `Option<Value>`, cloned.
    fn get(&mut self, cell: &CellRef) -> Result<String, BehaviorTreeError> {
        Ok(match cell {
            CellRef::Local(at) => format!("self.l[{at}].clone()"),
            CellRef::Stored(slot) => format!("self.s[{}].get()", self.slot(slot)?),
        })
    }

    fn get_or_unit(&mut self, cell: &CellRef) -> Result<String, BehaviorTreeError> {
        Ok(format!("{}.unwrap_or(rt::Value::Unit)", self.get(cell)?))
    }

    /// Set the cell to `Some(value)`.
    fn set(&mut self, cell: &CellRef, value: &str) -> Result<String, BehaviorTreeError> {
        self.set_opt(cell, &format!("Some({value})"))
    }

    fn set_opt(&mut self, cell: &CellRef, value: &str) -> Result<String, BehaviorTreeError> {
        Ok(match cell {
            CellRef::Local(at) => format!("self.l[{at}] = {value};"),
            CellRef::Stored(slot) => format!("let _ = self.s[{}].set({value});", self.slot(slot)?),
        })
    }

    fn write_back(
        &mut self,
        cell: &CellRef,
        value: &str,
        optional: bool,
    ) -> Result<String, BehaviorTreeError> {
        Ok(match cell {
            CellRef::Local(at) => {
                format!("rt::write_back_local(&mut self.l[{at}], {value}, {optional});")
            }
            CellRef::Stored(slot) => format!(
                "rt::write_back_slot(&*self.s[{}], {value}, {optional});",
                self.slot(slot)?
            ),
        })
    }

    /// An expression's value, `Value`, in a function returning a result.
    fn expr(&mut self, expr: &Expr) -> Result<String, BehaviorTreeError> {
        Ok(match expr {
            Expr::Const(value) => {
                let at = self.constant(value);
                format!("self.k[{at}].clone().unwrap_or(rt::Value::Unit)")
            }
            Expr::Cell(cell) => self.get_or_unit(cell)?,
            Expr::Select(source, path) => {
                format!("rt::select({}, &{})?", raw(&path.path), self.expr(source)?)
            }
        })
    }

    fn arg(&mut self, arg: &Arg) -> Result<String, BehaviorTreeError> {
        match arg {
            Arg::Cell(cell) => self.get_or_unit(cell),
            Arg::Computed(expr) => self.expr(expr),
        }
    }

    fn line(&mut self, line: &str) {
        self.code.push_str(line);
        self.code.push('\n');
    }

    fn write(&mut self, graph_yaml: &str) -> Result<(), BehaviorTreeError> {
        let compiled = self.compiled;
        let name = self.options.name.clone();
        let count = compiled.ops.len();
        let detached = compiled.detached.nodes.len();

        // The nodes.
        for at in 0..count {
            self.node(at)?;
        }
        // The end of a tick: the nodes active from now on, and the reset of
        // the ones halted, in id order.
        self.line("    fn end_tick(&mut self) {");
        self.line(&format!("        let mut active = [false; {count}];"));
        self.line(&format!("        for at in 0..{count} {{"));
        self.line("            active[at] = self.t[at] == 3 && (at == 0 || active[PARENTS[at] as usize]);");
        self.line("        }");
        for reset in &compiled.resets {
            let at = reset.node;
            let seed = self.constant(&reset.seed);
            let set = self.set(
                &reset.cell,
                &format!("self.k[{seed}].clone().unwrap_or(rt::Value::Unit)"),
            )?;
            self.line(&format!(
                "        if (self.a[{at}] || self.t[{at}] == 3) && !active[{at}] {{ {set} }}"
            ));
        }
        self.line("        self.a = active;");
        self.line(&format!("        self.t = [0; {count}];"));
        self.line("    }");
        // The detached nodes.
        for at in 0..detached {
            self.up(at)?;
            self.evaluate(at)?;
        }
        self.sinks()?;

        let nodes = std::mem::take(&mut self.code);
        let parents: Vec<String> = compiled
            .parents
            .iter()
            .map(|parent| {
                if *parent == usize::MAX {
                    "0".to_string()
                } else {
                    parent.to_string()
                }
            })
            .collect();
        let locals = yaml_serde::to_string(&compiled.cells.locals).map_err(|e| {
            BehaviorTreeError::InternalError {
                message: format!("the cells do not write as YAML: {e}"),
            }
        })?;
        let constants = yaml_serde::to_string(&self.constants).map_err(|e| {
            BehaviorTreeError::InternalError {
                message: format!("the constants do not write as YAML: {e}"),
            }
        })?;
        let keys: Vec<String> = self.slots.iter().map(|key| raw(key)).collect();

        let mut code = String::new();
        let _ = writeln!(
            code,
            "// Generated by arora-behavior-tree's codegen: do not edit."
        );
        let _ = writeln!(code, "#[allow(clippy::all, dead_code, unused_mut, unused_variables, unused_parens, non_snake_case, unreachable_code)]");
        let _ = writeln!(code, "mod __{} {{", name.to_lowercase());
        let _ = writeln!(code, "use ::arora_behavior_tree::compiled::rt;");
        let _ = writeln!(code, "use ::std::rc::Rc;");
        let _ = writeln!(
            code,
            "const PARENTS: [u32; {count}] = [{}];",
            parents.join(", ")
        );
        let _ = writeln!(
            code,
            "const KEYS: [&str; {}] = [{}];",
            keys.len(),
            keys.join(", ")
        );
        let _ = writeln!(code, "const LOCALS: &str = {};", raw(&locals));
        let _ = writeln!(code, "const CONSTANTS: &str = {};", raw(&constants));
        let _ = writeln!(code, "const GRAPH: &str = {};", raw(graph_yaml));
        let _ = writeln!(code, "/// The behavior, generated.");
        let _ = writeln!(code, "pub struct {name} {{");
        let _ = writeln!(code, "    l: Vec<Option<rt::Value>>,");
        let _ = writeln!(code, "    s: Vec<Rc<dyn rt::Slot>>,");
        let _ = writeln!(code, "    k: Vec<Option<rt::Value>>,");
        let _ = writeln!(code, "    a: [bool; {count}],");
        let _ = writeln!(code, "    t: [u8; {count}],");
        let _ = writeln!(code, "    dt: u64,");
        let _ = writeln!(code, "    dc: Vec<rt::Cache>,");
        let _ = writeln!(code, "}}");
        let _ = writeln!(code, "impl rt::Program for {name} {{");
        let _ = writeln!(code, "    fn new(store: &dyn rt::DataStore) -> Self {{");
        let _ = writeln!(code, "        {name} {{");
        let _ = writeln!(code, "            l: rt::values(LOCALS),");
        let _ = writeln!(code, "            s: KEYS.iter().map(|key| Rc::from(store.slot(&rt::Key::from(*key)))).collect(),");
        let _ = writeln!(code, "            k: rt::values(CONSTANTS),");
        let _ = writeln!(code, "            a: [false; {count}],");
        let _ = writeln!(code, "            t: [0; {count}],");
        let _ = writeln!(code, "            dt: 0,");
        let _ = writeln!(
            code,
            "            dc: (0..{detached}).map(|_| rt::Cache::default()).collect(),"
        );
        let _ = writeln!(code, "        }}");
        let _ = writeln!(code, "    }}");
        let _ = writeln!(code, "    fn tick(&mut self, c: &mut dyn rt::CallBridge) -> Result<rt::Status, rt::Error> {{");
        let _ = writeln!(code, "        self.dt += 1;");
        let _ = writeln!(code, "        let status = self.t0(c);");
        let _ = writeln!(code, "        self.end_tick();");
        let _ = writeln!(code, "        let sinks = self.sinks(c);");
        let _ = writeln!(code, "        let status = status.map_err(rt::wrap)?;");
        let _ = writeln!(code, "        sinks?;");
        let _ = writeln!(code, "        Ok(status)");
        let _ = writeln!(code, "    }}");
        let _ = writeln!(code, "    fn graph() -> &'static str {{ GRAPH }}");
        let _ = writeln!(code, "}}");
        let _ = writeln!(code, "impl {name} {{");
        code.push_str(&nodes);
        let _ = writeln!(code, "}}");
        let _ = writeln!(code, "}}");
        let _ = writeln!(code, "pub use __{}::{name};", name.to_lowercase());
        self.code = code;
        Ok(())
    }

    /// `t{at}`, the node's tick recorded, and `n{at}`, its tick.
    fn node(&mut self, at: usize) -> Result<(), BehaviorTreeError> {
        let compiled = self.compiled;
        let id = compiled.ids[at];
        let op = &compiled.ops[at];
        let children: Vec<usize> = compiled.children[at].to_vec();
        self.line(&format!(
            "    #[inline] fn t{at}(&mut self, c: &mut dyn rt::CallBridge) -> Result<rt::Status, rt::Error> {{ let r = self.n{at}(c); self.t[{at}] = rt::code(&r); r }}"
        ));
        self.line(&format!(
            "    fn n{at}(&mut self, c: &mut dyn rt::CallBridge) -> Result<rt::Status, rt::Error> {{"
        ));
        self.line(&format!("        let first = !self.a[{at}];"));
        if let Some(pulls) = &compiled.pulls[at] {
            for pull in pulls.iter() {
                self.line(&format!("        self.u{pull}(c)?;"));
            }
        }
        let tick = |child: usize| format!("self.t{child}(c).map_err(rt::wrap)?");
        let one_child = |what: &str| -> Result<usize, String> {
            match children[..] {
                [child] => Ok(child),
                _ => Err(format!(
                    "        return Err(rt::inconsistent({}.to_string()));",
                    raw(&format!("{what} {id} needs exactly one child"))
                )),
            }
        };
        match op {
            Op::Status(s) => self.line(&format!("        Ok({})", status(*s))),
            Op::Sequence => {
                for &child in &children {
                    self.line(&format!(
                        "        match {} {{ rt::Status::Success => {{}} other => return Ok(other) }}",
                        tick(child)
                    ));
                }
                self.line("        Ok(rt::Status::Success)");
            }
            Op::Fallback => {
                if children.is_empty() {
                    self.line("        Ok(rt::Status::Success)");
                } else {
                    for &child in &children {
                        self.line(&format!(
                            "        match {} {{ rt::Status::Failure => {{}} other => return Ok(other) }}",
                            tick(child)
                        ));
                    }
                    self.line("        Ok(rt::Status::Failure)");
                }
            }
            Op::Parallel => {
                self.line("        let mut success = true;");
                self.line("        let mut failure = false;");
                for &child in &children {
                    self.line(&format!(
                        "        match {} {{ rt::Status::Success => {{}} rt::Status::Failure => {{ success = false; failure = true; }} rt::Status::Running => success = false }}",
                        tick(child)
                    ));
                }
                self.line("        Ok(if success { rt::Status::Success } else if failure { rt::Status::Failure } else { rt::Status::Running })");
            }
            Op::Inverter => match one_child("inverter") {
                Ok(child) => self.line(&format!(
                    "        Ok(match {} {{ rt::Status::Success => rt::Status::Failure, rt::Status::Failure => rt::Status::Success, rt::Status::Running => rt::Status::Running }})",
                    tick(child)
                )),
                Err(refusal) => self.line(&refusal),
            },
            Op::SequenceStar(index) | Op::FallbackStar(index) => {
                let (going, ending) = match op {
                    Op::SequenceStar(_) => ("rt::Status::Success", "rt::Status::Success"),
                    _ => ("rt::Status::Failure", "rt::Status::Failure"),
                };
                let read = self.get(index)?;
                self.line(&format!(
                    "        let mut current = match {read} {{ Some(rt::Value::U16(index)) => index, _ => 0 }};"
                ));
                self.line(&format!("        let mut status = {ending};"));
                self.line(&format!("        while (current as usize) < {} {{", children.len()));
                self.line("            let ticked = match current {");
                for (k, &child) in children.iter().enumerate() {
                    self.line(&format!("                {k} => {},", tick(child)));
                }
                self.line("                _ => unreachable!(),");
                self.line("            };");
                self.line(&format!(
                    "            if ticked == {going} {{ current += 1; }} else {{ status = ticked; break; }}"
                ));
                self.line("        }");
                self.line("        if status != rt::Status::Running { current = 0; }");
                let set = self.set(index, "rt::Value::U16(current)")?;
                self.line(&format!("        {set}"));
                self.line("        Ok(status)");
            }
            Op::Retry { bound, attempts } => match one_child("retry") {
                Err(refusal) => self.line(&refusal),
                Ok(child) => {
                    let bound = match bound {
                        Some(bound) => format!("rt::attempts_bound(&{})", self.arg(bound)?),
                        None => "None".to_string(),
                    };
                    self.line(&format!("        let bound: Option<i64> = {bound};"));
                    let read = self.get(attempts)?;
                    self.line(&format!(
                        "        let count = match {read} {{ Some(rt::Value::U32(attempts)) => attempts, _ => 0 }};"
                    ));
                    let zero = self.set(attempts, "rt::Value::U32(0)")?;
                    let counted = self.set(attempts, "rt::Value::U32(count)")?;
                    self.line(&format!(
                        "        if bound == Some(0) {{ {zero} return Ok(rt::Status::Failure); }}"
                    ));
                    self.line(&format!("        Ok(match {} {{", tick(child)));
                    self.line(&format!(
                        "            rt::Status::Success => {{ {zero} rt::Status::Success }}"
                    ));
                    self.line("            rt::Status::Running => rt::Status::Running,");
                    self.line("            rt::Status::Failure => {");
                    self.line("                let count = count.saturating_add(1);");
                    self.line(&format!(
                        "                if bound.is_none_or(|bound| i64::from(count) < bound) {{ {counted} rt::Status::Running }} else {{ {zero} rt::Status::Failure }}"
                    ));
                    self.line("            }");
                    self.line("        })");
                }
            },
            Op::Timeout { seconds, t, started } => match one_child("timeout") {
                Err(refusal) => self.line(&refusal),
                Ok(child) => {
                    let limit = self.arg(seconds)?;
                    let now = self.arg(t)?;
                    let since = self.get_or_unit(started)?;
                    self.line(&format!("        let limit = {limit};"));
                    self.line(&format!(
                        "        let limit = rt::seconds(&limit).ok_or_else(|| rt::inconsistent(format!({}, limit)))?;",
                        raw(&format!("timeout {id}: seconds {{:?}}"))
                    ));
                    self.line(&format!("        let now = {now};"));
                    self.line(&format!(
                        "        let now_seconds = rt::clock_seconds(&now).ok_or_else(|| rt::inconsistent(format!({}, now)))?;",
                        raw(&format!("timeout {id}: the clock t reads {{:?}}"))
                    ));
                    self.line(&format!("        let mut since = {since};"));
                    self.line("        if first || rt::clock_seconds(&since).is_none() { since = now.clone(); }");
                    self.line("        let elapsed = match (&now, &since) {");
                    self.line("            (rt::Value::U64(now), rt::Value::U64(since)) => now.saturating_sub(*since) as f64 / 1e9,");
                    self.line("            _ => now_seconds - rt::clock_seconds(&since).unwrap_or(now_seconds),");
                    self.line("        };");
                    self.line(&format!(
                        "        let status = if limit <= 0.0 || elapsed >= limit {{ rt::Status::Failure }} else {{ {} }};",
                        tick(child)
                    ));
                    let set = self.set(
                        started,
                        "if status == rt::Status::Running { since } else { rt::Value::Unit }",
                    )?;
                    self.line(&format!("        {set}"));
                    self.line("        Ok(status)");
                }
            },
            Op::IsTrue(value) => {
                let refusal = raw(&format!("is_true {id}: {{:?}} is not a bool"));
                match value {
                    Arg::Cell(CellRef::Local(cell)) => {
                        self.line(&format!("        match &self.l[{cell}] {{"));
                        self.line("            Some(rt::Value::Boolean(true)) => Ok(rt::Status::Success),");
                        self.line("            Some(rt::Value::Boolean(false)) => Ok(rt::Status::Failure),");
                        self.line(&format!(
                            "            other => Err(rt::inconsistent(format!({refusal}, other.clone().unwrap_or(rt::Value::Unit)))),"
                        ));
                        self.line("        }");
                    }
                    value => {
                        let value = self.arg(value)?;
                        self.line(&format!("        match {value} {{"));
                        self.line("            rt::Value::Boolean(true) => Ok(rt::Status::Success),");
                        self.line("            rt::Value::Boolean(false) => Ok(rt::Status::Failure),");
                        self.line(&format!(
                            "            other => Err(rt::inconsistent(format!({refusal}, other))),"
                        ));
                        self.line("        }");
                    }
                }
            }
            Op::Equal(a, b) => {
                let a = self.arg(a)?;
                let b = self.arg(b)?;
                self.line(&format!("        let a = {a};"));
                self.line(&format!("        let b = {b};"));
                self.line("        Ok(if a == b { rt::Status::Success } else { rt::Status::Failure })");
            }
            Op::Unpack { values, outputs } => match outputs {
                None => self.line(&format!(
                    "        Err(rt::inconsistent({}.to_string()))",
                    raw(&format!("Unpack node {id} has no bound outputs"))
                )),
                Some(outputs) => {
                    let values = self.arg(values)?;
                    self.line(&format!("        match {values}.into_elements() {{"));
                    self.line(&format!(
                        "            Ok(values) if values.len() >= {} => {{",
                        outputs.len()
                    ));
                    self.line("                let mut values = values.into_iter();");
                    for output in outputs.iter() {
                        self.line("                let value = values.next().unwrap_or(rt::Value::Unit);");
                        if let Some(cell) = output {
                            let set = self.set(cell, "value")?;
                            self.line(&format!(
                                "                if value != rt::Value::Unit {{ {set} }}"
                            ));
                        }
                    }
                    self.line("                Ok(rt::Status::Success)");
                    self.line("            }");
                    self.line("            _ => Ok(rt::Status::Failure),");
                    self.line("        }");
                }
            },
            Op::Scatter { .. } => return Err(unsupported("scatter")),
            Op::Core {
                function,
                parameters,
            } => {
                self.line("        let cells = [");
                let mut lent = Vec::new();
                for (k, (parameter, source)) in parameters.iter().enumerate() {
                    let cell = match source {
                        Arg::Cell(CellRef::Local(at)) => {
                            lent.push((k, *at));
                            format!("rt::lend(&self.l[{at}])")
                        }
                        Arg::Cell(CellRef::Stored(slot)) => {
                            format!("rt::stored(&self.s[{}])", self.slot(slot)?)
                        }
                        Arg::Computed(expr) => format!("rt::local_with({})", self.expr(expr)?),
                    };
                    self.line(&format!("            ({}, {cell}),", uuid(*parameter)));
                }
                self.line("        ];");
                self.line(&format!(
                    "        let status = rt::tick_core({}, {}, &cells);",
                    uuid(*function),
                    uuid(id)
                ));
                for (k, at) in lent {
                    self.line(&format!("        self.l[{at}] = rt::cell_value(&cells[{k}].1);"));
                }
                self.line("        status");
            }
            Op::Leaf(leaf) => self.leaf(leaf)?,
            Op::Missing(function) => self.line(&format!(
                "        Err(rt::function_not_found({}))",
                uuid(*function)
            )),
        }
        self.line("    }");
        Ok(())
    }

    /// The values an inlined call is lent, `[Option<&Value>; n]`, the store
    /// keys' read into `o{k}` first.
    fn lend(&mut self, cells: &[&CellRef]) -> Result<(String, String), BehaviorTreeError> {
        let mut reads = String::new();
        let mut lent = Vec::new();
        for (k, cell) in cells.iter().enumerate() {
            match cell {
                CellRef::Local(at) => {
                    lent.push(format!("Some(self.l[{at}].as_ref().unwrap_or(&rt::UNIT))"))
                }
                CellRef::Stored(slot) => {
                    let _ = write!(reads, "let o{k} = self.s[{}].get(); ", self.slot(slot)?);
                    lent.push(format!("Some(o{k}.as_ref().unwrap_or(&rt::UNIT))"));
                }
            }
        }
        Ok((reads, format!("[{}]", lent.join(", "))))
    }

    fn leaf(&mut self, leaf: &Leaf) -> Result<(), BehaviorTreeError> {
        // Inlined, when the function answers these values.
        let cells: Option<Vec<&CellRef>> = leaf
            .arguments
            .iter()
            .map(|argument| match &argument.source {
                Arg::Cell(cell) if !argument.optional => Some(cell),
                _ => None,
            })
            .collect();
        if let (Some(cells), Some((ret, optional)), None, Some(inlining)) =
            (cells, &leaf.ret, leaf.activated, &self.options.inlining)
        {
            let parameters: Vec<Uuid> = leaf.arguments.iter().map(|a| a.parameter).collect();
            if cells.len() <= INLINED_ARGUMENTS {
                if let Some(plan) = inlining(leaf.function, &parameters) {
                    let (reads, lent) = self.lend(&cells)?;
                    let write = self.write_back(ret, "answer", *optional)?;
                    self.line(&format!(
                        "        let answer = {{ {reads}const {{ {plan} }}.eval(&{lent}) }};"
                    ));
                    self.line(&format!(
                        "        if let Some(answer) = answer {{ {write} return Ok(rt::Status::Success); }}"
                    ));
                }
            }
        }
        self.line(&format!(
            "        let mut args: Vec<(rt::Uuid, rt::Value)> = Vec::with_capacity({});",
            leaf.arguments.len() + 1
        ));
        let mut selected = Vec::new();
        for argument in &leaf.arguments {
            let value = match &argument.source {
                Arg::Cell(cell) => self.get(cell)?,
                Arg::Computed(expr) => {
                    selected.push(argument.parameter);
                    format!(
                        "Some({}).filter(|value| *value != rt::Value::Unit)",
                        self.expr(expr)?
                    )
                }
            };
            self.line(&format!(
                "        args.push(({}, rt::argument_value({value}, {})));",
                uuid(argument.parameter),
                argument.optional
            ));
        }
        if let Some(parameter) = leaf.activated {
            self.line(&format!(
                "        args.push(({}, rt::Value::Boolean(first)));",
                uuid(parameter)
            ));
        }
        self.line(&format!(
            "        let result = c.arora_call_values(Some({}), {}, args).map_err(rt::call_error)?;",
            uuid(leaf.module),
            uuid(leaf.function)
        ));
        self.line("        for mutated in result.mutated {");
        for parameter in &selected {
            self.line(&format!(
                "            if mutated.id == {} {{ continue; }}",
                uuid(*parameter)
            ));
        }
        let mut arms = Vec::new();
        for (parameter, cell, optional) in &leaf.written {
            let write = self.write_back(cell, "*mutated.value", *optional)?;
            arms.push(format!(
                "            if mutated.id == {} {{ {write} continue; }}",
                uuid(*parameter)
            ));
        }
        for arm in arms {
            self.line(&arm);
        }
        self.line("            return Err(rt::unknown_mutation(mutated.id));");
        self.line("        }");
        match &leaf.ret {
            Some((cell, optional)) => {
                let write = self.write_back(cell, "result.ret", *optional)?;
                self.line(&format!("        {write}"));
                self.line("        Ok(rt::Status::Success)");
            }
            None => self.line(
                "        Ok(rt::Status::try_from(result.ret).unwrap_or(rt::Status::Success))",
            ),
        }
        Ok(())
    }

    /// `u{at}`: bring the detached node up to date, at most once a tick.
    fn up(&mut self, at: usize) -> Result<(), BehaviorTreeError> {
        let node = &self.compiled.detached.nodes[at];
        let id = node.id;
        let reads: Vec<usize> = node.reads.to_vec();
        self.line(&format!(
            "    fn u{at}(&mut self, c: &mut dyn rt::CallBridge) -> Result<(), rt::Error> {{"
        ));
        self.line(&format!("        if self.dc[{at}].tick == self.dt {{"));
        self.line(&format!(
            "            return match &self.dc[{at}].failed {{ None => Ok(()), Some(why) => Err(rt::failed_this_tick({}, why)) }};",
            uuid(id)
        ));
        self.line("        }");
        for read in reads {
            self.line(&format!(
                "        if let Err(e) = self.u{read}(c) {{ self.dc[{at}].tick = self.dt; self.dc[{at}].failed = Some(e.to_string()); return Err(e); }}"
            ));
        }
        self.line(&format!("        match self.e{at}(c) {{"));
        self.line(&format!(
            "            Ok(()) => {{ self.dc[{at}].tick = self.dt; self.dc[{at}].failed = None; Ok(()) }}"
        ));
        self.line(&format!(
            "            Err(e) => {{ self.dc[{at}].tick = self.dt; self.dc[{at}].failed = Some(e.to_string()); Err(e) }}"
        ));
        self.line("        }");
        self.line("    }");
        Ok(())
    }

    /// `e{at}`: evaluate the detached node, its reads up to date.
    fn evaluate(&mut self, at: usize) -> Result<(), BehaviorTreeError> {
        let node = &self.compiled.detached.nodes[at];
        self.line(&format!(
            "    fn e{at}(&mut self, c: &mut dyn rt::CallBridge) -> Result<(), rt::Error> {{"
        ));
        // Inlined, when the function answers these values.
        if let Some(inlining) = &self.options.inlining {
            let cells: Option<Vec<&CellRef>> = node
                .arguments
                .iter()
                .map(|argument| match &argument.source {
                    DetachedSource::Cell(Some(cell)) if !argument.optional => Some(cell),
                    _ => None,
                })
                .collect();
            if let (Some(cells), true) = (
                cells,
                node.cells_only
                    && node.outputs.len() == 1
                    && node.outputs[0].port == _RET_PARAM_ID
                    && node.arguments.len() <= INLINED_ARGUMENTS,
            ) {
                let parameters: Vec<Uuid> = node.arguments.iter().map(|a| a.parameter).collect();
                if let Some(plan) = inlining(node.function, &parameters) {
                    let (reads, lent) = self.lend(&cells)?;
                    let output = &node.outputs[0];
                    let write = self.write_back(&output.cell, "answer", output.optional)?;
                    self.line(&format!(
                        "        let answer = {{ {reads}const {{ {plan} }}.eval(&{lent}) }};"
                    ));
                    self.line("        if let Some(answer) = answer {");
                    self.line(&format!("            self.dc[{at}].arguments = None;"));
                    if node.sink {
                        self.line(&format!("            self.dc[{at}].outputs.clear();"));
                        self.line(&format!(
                            "            self.dc[{at}].outputs.push(({}, answer.clone()));",
                            uuid(_RET_PARAM_ID)
                        ));
                    }
                    self.line(&format!("            {write}"));
                    self.line("            return Ok(());");
                    self.line("        }");
                }
            }
        }
        for output in &node.outputs {
            if let (true, Some(key)) = (output.port != _RET_PARAM_ID, &output.publish) {
                let read = self.get(key)?;
                let set = self.set_opt(&output.cell, &read)?;
                self.line(&format!("        {set}"));
            }
        }
        self.line("        let mut known_changed = false;");
        let count = node.arguments.len();
        if node.cells_only {
            let mut checks = vec![format!("cached.len() == {count}")];
            for (k, argument) in node.arguments.iter().enumerate() {
                let value = match &argument.source {
                    DetachedSource::Cell(Some(CellRef::Local(cell))) => {
                        format!("self.l[{cell}].as_ref()")
                    }
                    DetachedSource::Cell(Some(CellRef::Stored(slot))) => {
                        format!("self.s[{}].get().as_ref()", self.slot(slot)?)
                    }
                    DetachedSource::Cell(None) => "None".to_string(),
                    DetachedSource::Computed(_) => "None".to_string(),
                };
                checks.push(format!(
                    "rt::holds({value}, &cached[{k}], {})",
                    argument.optional
                ));
            }
            self.line(&format!(
                "        let unchanged = match &self.dc[{at}].arguments {{ Some(cached) => {{ let unchanged = {}; known_changed = !unchanged; unchanged }} None => false }};",
                checks.join(" && ")
            ));
            self.line("        if unchanged {");
            if node.rewrites {
                self.rewrite(at, "            ")?;
            }
            self.line("            return Ok(());");
            self.line("        }");
        }
        self.line(&format!(
            "        let mut values: Vec<rt::Value> = Vec::with_capacity({count});"
        ));
        for argument in &node.arguments {
            let value = match &argument.source {
                DetachedSource::Computed(expr) => format!(
                    "Some({}).filter(|value| *value != rt::Value::Unit)",
                    self.expr(expr)?
                ),
                DetachedSource::Cell(Some(cell)) => self.get(cell)?,
                DetachedSource::Cell(None) => "None".to_string(),
            };
            self.line(&format!(
                "        values.push(rt::argument_value({value}, {}));",
                argument.optional
            ));
        }
        self.line(&format!(
            "        let changed = known_changed || self.dc[{at}].arguments.as_ref() != Some(&values);"
        ));
        self.line("        if !changed {");
        if node.rewrites {
            self.rewrite(at, "            ")?;
        }
        self.line("            return Ok(());");
        self.line("        }");
        let Some(module) = node.module else {
            self.line(&format!(
                "        Err(rt::function_not_found({}))",
                uuid(node.function)
            ));
            self.line("    }");
            return Ok(());
        };
        let args: Vec<String> = node
            .arguments
            .iter()
            .enumerate()
            .map(|(k, argument)| format!("({}, &values[{k}])", uuid(argument.parameter)))
            .collect();
        self.line(&format!(
            "        let result = c.arora_call_borrowed(Some({}), {}, &[{}]).map_err(rt::call_error)?;",
            uuid(module),
            uuid(node.function),
            args.join(", ")
        ));
        self.line(&format!(
            "        let mut results: Vec<(rt::Uuid, rt::Value)> = Vec::with_capacity({});",
            node.outputs.len().max(1)
        ));
        if node.outputs.len() > 1 {
            for (k, argument) in node.arguments.iter().enumerate() {
                if node
                    .outputs
                    .iter()
                    .any(|output| output.port == argument.parameter)
                {
                    self.line(&format!(
                        "        results.push(({}, values[{k}].clone()));",
                        uuid(argument.parameter)
                    ));
                }
            }
        }
        self.line(&format!(
            "        results.push(({}, result.ret));",
            uuid(_RET_PARAM_ID)
        ));
        self.line("        for mutated in result.mutated {");
        self.line("            match results.iter_mut().find(|(port, _)| *port == mutated.id) {");
        self.line("                Some((_, value)) => *value = *mutated.value,");
        self.line("                None => results.push((mutated.id, *mutated.value)),");
        self.line("            }");
        self.line("        }");
        for output in &node.outputs {
            let write = self.write_back(&output.cell, "value", output.optional)?;
            self.line(&format!(
                "        if let Some(value) = results.iter().find(|(port, _)| *port == {}).map(|(_, value)| value.clone()) {{ {write} }}",
                uuid(output.port)
            ));
        }
        self.line(&format!("        self.dc[{at}].arguments = Some(values);"));
        self.line(&format!("        self.dc[{at}].outputs = results;"));
        self.line("        Ok(())");
        self.line("    }");
        Ok(())
    }

    /// The cached outputs of the detached node `at` written back.
    fn rewrite(&mut self, at: usize, indent: &str) -> Result<(), BehaviorTreeError> {
        let outputs: Vec<(Uuid, CellRef, bool)> = self.compiled.detached.nodes[at]
            .outputs
            .iter()
            .map(|output| (output.port, output.cell.clone(), output.optional))
            .collect();
        for (port, cell, optional) in outputs {
            let write = self.write_back(&cell, "value", optional)?;
            self.line(&format!(
                "{indent}if let Some(value) = self.dc[{at}].outputs.iter().find(|(port, _)| *port == {}).map(|(_, value)| value.clone()) {{ {write} }}",
                uuid(port)
            ));
        }
        Ok(())
    }

    /// `sinks`: the sinks brought up to date and published, then the
    /// observed nodes.
    fn sinks(&mut self) -> Result<(), BehaviorTreeError> {
        let detached = &self.compiled.detached;
        self.line("    fn sinks(&mut self, c: &mut dyn rt::CallBridge) -> Result<(), rt::Error> {");
        self.line("        let mut failure: Option<rt::Error> = None;");
        for &sink in &detached.sinks {
            self.line(&format!(
                "        if let Err(e) = self.u{sink}(c) {{ failure.get_or_insert(e); }}"
            ));
        }
        for &sink in &detached.sinks {
            let outputs: Vec<(Uuid, Option<CellRef>, bool)> = detached.nodes[sink]
                .outputs
                .iter()
                .map(|output| (output.port, output.publish.clone(), output.optional))
                .collect();
            self.line(&format!("        if self.dc[{sink}].failed.is_none() {{"));
            for (port, publish, optional) in outputs {
                if let Some(key) = publish {
                    let write = self.write_back(&key, "value", optional)?;
                    self.line(&format!(
                        "            if let Some(value) = self.dc[{sink}].outputs.iter().find(|(port, _)| *port == {}).map(|(_, value)| value.clone()) {{ {write} }}",
                        uuid(port)
                    ));
                }
            }
            self.line("        }");
        }
        for &observed in &detached.observed {
            self.line(&format!(
                "        if let Err(e) = self.u{observed}(c) {{ failure.get_or_insert(e); }}"
            ));
        }
        self.line("        failure.map_or(Ok(()), Err)");
        self.line("    }");
        Ok(())
    }
}

/// Include the Rust a `build.rs` generated with [`generate`] into
/// `$OUT_DIR/<name>.rs`.
#[macro_export]
macro_rules! include_behavior {
    ($name:literal) => {
        include!(concat!(env!("OUT_DIR"), "/", $name, ".rs"));
    };
}
