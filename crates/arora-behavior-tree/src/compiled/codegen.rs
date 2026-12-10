//! A behavior tree generated as Rust, ahead of time, from its text: its hot
//! path as code, the rest as tables. Each attached node is a function of its
//! own, its control flow, its children and the scalar computations it reads
//! spelled out in it; what is bulky and seldom taken (a module leaf's call, a
//! detached node's general evaluation, a sink's publication, the halt resets)
//! is one shared function of [`rt`](super::rt) reading the node's entry in a
//! `static` table. The tree's tree-local cells are side by side in one array
//! and its store keys resolved once, by name, when it starts. A tick of the
//! generated tree does what a tick of the interpreter does, to the same store
//! writes in the same order.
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
/// and the parameters a node passes, in order, the path of a function
/// `fn(&[Option<&Value>]) -> Option<Value>` answering as the call does, to
/// the bit, or saying it does not.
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
        leaves: Vec::new(),
        leaf_of: compiled
            .ops
            .iter()
            .scan(0, |next, op| {
                Some(matches!(op, Op::Leaf(_)).then(|| {
                    *next += 1;
                    *next - 1
                }))
            })
            .collect(),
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
    /// The module leaves' table entries.
    leaves: Vec<String>,
    /// Each attached node's place among the leaves, if it is one.
    leaf_of: Vec<Option<usize>>,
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

fn yaml<T: serde::Serialize>(what: &str, value: &T) -> Result<String, BehaviorTreeError> {
    yaml_serde::to_string(value).map_err(|e| BehaviorTreeError::InternalError {
        message: format!("the {what} do not write as YAML: {e}"),
    })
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

    /// The cell as a table holds it, `rt::C`.
    fn c(&mut self, cell: &CellRef) -> Result<String, BehaviorTreeError> {
        Ok(match cell {
            CellRef::Local(at) => format!("rt::C::L({at})"),
            CellRef::Stored(slot) => format!("rt::C::S({})", self.slot(slot)?),
        })
    }

    /// An expression as a table holds it, `rt::E`.
    fn e(&mut self, expr: &Expr) -> Result<String, BehaviorTreeError> {
        Ok(match expr {
            Expr::Const(value) => format!("rt::E::K({})", self.constant(value)),
            Expr::Cell(cell) => format!("rt::E::C({})", self.c(cell)?),
            Expr::Select(source, path) => {
                format!("rt::E::Select(&{}, {})", self.e(source)?, raw(&path.path))
            }
        })
    }

    /// The cell's value, `Option<Value>`, cloned.
    fn get(&mut self, cell: &CellRef) -> Result<String, BehaviorTreeError> {
        Ok(match cell {
            CellRef::Local(at) => format!("self.c.l[{at}].clone()"),
            CellRef::Stored(slot) => format!("self.c.s[{}].get()", self.slot(slot)?),
        })
    }

    fn get_or_unit(&mut self, cell: &CellRef) -> Result<String, BehaviorTreeError> {
        Ok(format!("{}.unwrap_or(rt::Value::Unit)", self.get(cell)?))
    }

    /// Set the cell to `Some(value)`.
    fn set(&mut self, cell: &CellRef, value: &str) -> Result<String, BehaviorTreeError> {
        Ok(match cell {
            CellRef::Local(at) => format!("self.c.l[{at}] = Some({value});"),
            CellRef::Stored(slot) => {
                format!("let _ = self.c.s[{}].set(Some({value}));", self.slot(slot)?)
            }
        })
    }

    /// A native's argument's value, `Value`, in a function returning a
    /// result.
    fn arg(&mut self, arg: &Arg) -> Result<String, BehaviorTreeError> {
        match arg {
            Arg::Cell(cell) => self.get_or_unit(cell),
            Arg::Computed(expr) => Ok(format!(
                "{}.value(&self.c).map_err(|e| self.park(e))?",
                self.e(expr)?
            )),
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

        // The attached nodes' code.
        for at in 0..count {
            self.node(at)?;
        }
        let nodes = std::mem::take(&mut self.code);

        // The tables.
        let mut tables = String::new();
        let mut entries = Vec::with_capacity(detached);
        for at in 0..detached {
            entries.push(self.detached_entry(at)?);
        }
        let _ = writeln!(tables, "static DETACHED: [rt::Detached; {detached}] = [");
        for entry in entries {
            let _ = writeln!(tables, "    {entry},");
        }
        let _ = writeln!(tables, "];");
        let leaves = std::mem::take(&mut self.leaves);
        let _ = writeln!(tables, "static LEAVES: [rt::Leaf; {}] = [", leaves.len());
        for entry in &leaves {
            let _ = writeln!(tables, "    {entry},");
        }
        let _ = writeln!(tables, "];");
        let mut resets = Vec::new();
        for reset in &compiled.resets {
            let seed = self.constant(&reset.seed);
            let cell = self.c(&reset.cell)?;
            resets.push(format!(
                "rt::Reset {{ node: {}, cell: {cell}, seed: {seed} }}",
                reset.node
            ));
        }
        let _ = writeln!(
            tables,
            "static RESETS: [rt::Reset; {}] = [{}];",
            resets.len(),
            resets.join(", ")
        );
        let sinks: Vec<String> = compiled
            .detached
            .sinks
            .iter()
            .map(|at| at.to_string())
            .collect();
        let observed: Vec<String> = compiled
            .detached
            .observed
            .iter()
            .map(|at| at.to_string())
            .collect();
        let _ = writeln!(
            tables,
            "static SINKS: [u32; {}] = [{}];",
            sinks.len(),
            sinks.join(", ")
        );
        let _ = writeln!(
            tables,
            "static OBSERVED: [u32; {}] = [{}];",
            observed.len(),
            observed.join(", ")
        );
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
        let _ = writeln!(
            tables,
            "static PARENTS: [u32; {count}] = [{}];",
            parents.join(", ")
        );
        let keys: Vec<String> = self.slots.iter().map(|key| raw(key)).collect();
        let _ = writeln!(
            tables,
            "static KEYS: [&str; {}] = [{}];",
            keys.len(),
            keys.join(", ")
        );
        let locals = yaml("cells", &compiled.cells.locals)?;
        let constants = yaml("constants", &self.constants)?;
        let _ = writeln!(tables, "const LOCALS: &str = {};", raw(&locals));
        let _ = writeln!(tables, "const CONSTANTS: &str = {};", raw(&constants));
        let _ = writeln!(tables, "const GRAPH: &str = {};", raw(graph_yaml));

        let root = match self.leaf_of[0] {
            Some(leaf) => format!("self.leaf({leaf}, c)"),
            None => "self.t0(c)".to_string(),
        };
        let mut code = String::new();
        let _ = writeln!(
            code,
            "// Generated by arora-behavior-tree's codegen: do not edit."
        );
        let _ = writeln!(code, "#[allow(clippy::all, dead_code, unused_mut, unused_variables, unused_parens, non_snake_case, non_upper_case_globals, unreachable_code)]");
        let _ = writeln!(code, "mod __{} {{", name.to_lowercase());
        let _ = writeln!(code, "use ::arora_behavior_tree::compiled::rt;");
        let _ = writeln!(code, "use ::std::rc::Rc;");
        code.push_str(&tables);
        let _ = writeln!(code, "/// The behavior, generated.");
        let _ = writeln!(code, "pub struct {name} {{");
        let _ = writeln!(code, "    c: rt::Cells,");
        let _ = writeln!(code, "    a: [bool; {count}],");
        let _ = writeln!(code, "    t: [u8; {count}],");
        let _ = writeln!(code, "    dt: u64,");
        let _ = writeln!(code, "    dc: Vec<rt::Cache>,");
        let _ = writeln!(code, "    err: Option<rt::Error>,");
        let _ = writeln!(code, "}}");
        let _ = writeln!(code, "impl rt::Program for {name} {{");
        let _ = writeln!(code, "    fn new(store: &dyn rt::DataStore) -> Self {{");
        let _ = writeln!(code, "        {name} {{");
        let _ = writeln!(code, "            c: rt::Cells {{");
        let _ = writeln!(code, "                l: rt::values(LOCALS),");
        let _ = writeln!(code, "                s: KEYS.iter().map(|key| Rc::from(store.slot(&rt::Key::from(*key)))).collect(),");
        let _ = writeln!(code, "                k: rt::values(CONSTANTS),");
        let _ = writeln!(code, "            }},");
        let _ = writeln!(code, "            a: [false; {count}],");
        let _ = writeln!(code, "            t: [0; {count}],");
        let _ = writeln!(code, "            dt: 0,");
        let _ = writeln!(
            code,
            "            dc: (0..{detached}).map(|_| rt::Cache::default()).collect(),"
        );
        let _ = writeln!(code, "            err: None,");
        let _ = writeln!(code, "        }}");
        let _ = writeln!(code, "    }}");
        let _ = writeln!(code, "    fn tick(&mut self, c: &mut dyn rt::CallBridge) -> Result<rt::Status, rt::Error> {{");
        let _ = writeln!(code, "        self.dt += 1;");
        let _ = writeln!(code, "        let status = {root}.map_err(|()| rt::wrap(self.err.take().expect(\"a failed tick parks its error\")));");
        let _ = writeln!(
            code,
            "        rt::end_tick(&mut self.c, &mut self.a, &mut self.t, &PARENTS, &RESETS);"
        );
        let _ = writeln!(code, "        let sinks = self.sinks(c);");
        let _ = writeln!(code, "        let status = status.map_err(rt::wrap)?;");
        let _ = writeln!(code, "        sinks?;");
        let _ = writeln!(code, "        Ok(status)");
        let _ = writeln!(code, "    }}");
        let _ = writeln!(code, "    fn graph() -> &'static str {{ GRAPH }}");
        let _ = writeln!(code, "}}");
        let _ = writeln!(code, "impl {name} {{");
        code.push_str(&nodes);
        // Bring a detached node up to date, at most once a tick: the nodes it
        // reads first, from its table entry.
        let _ = writeln!(
            code,
            "    fn up(&mut self, d: usize, c: &mut dyn rt::CallBridge) -> Result<(), ()> {{"
        );
        let _ = writeln!(code, "        if self.dc[d].tick == self.dt {{");
        let _ = writeln!(code, "            return match &self.dc[d].failed {{ None => Ok(()), Some(why) => {{ self.err = Some(rt::failed_this_tick(DETACHED[d].id, why)); Err(()) }} }};");
        let _ = writeln!(code, "        }}");
        let _ = writeln!(code, "        for &read in DETACHED[d].reads {{");
        let _ = writeln!(code, "            if self.up(read as usize, c).is_err() {{ self.dc[d].tick = self.dt; self.dc[d].failed = self.err.as_ref().map(|e| e.to_string()); return Err(()); }}");
        let _ = writeln!(code, "        }}");
        let _ = writeln!(
            code,
            "        let outcome = rt::evaluate(&mut self.c, &mut self.dc[d], &DETACHED[d], c);"
        );
        let _ = writeln!(code, "        self.dc[d].tick = self.dt;");
        let _ = writeln!(code, "        match outcome {{ Ok(()) => {{ self.dc[d].failed = None; Ok(()) }} Err(e) => {{ self.dc[d].failed = Some(e.to_string()); self.err = Some(e); Err(()) }} }}");
        let _ = writeln!(code, "    }}");
        let _ = writeln!(code, "    #[cold] #[inline(never)] fn park(&mut self, e: rt::Error) {{ self.err = Some(e); }}");
        // A module leaf's tick, from its table entry.
        let _ = writeln!(code, "    fn leaf(&mut self, j: usize, c: &mut dyn rt::CallBridge) -> Result<rt::Status, ()> {{");
        let _ = writeln!(code, "        let leaf = &LEAVES[j];");
        let _ = writeln!(code, "        let at = leaf.node as usize;");
        let _ = writeln!(code, "        let first = !self.a[at];");
        let _ = writeln!(code, "        for &pull in leaf.pulls {{ if self.up(pull as usize, c).is_err() {{ self.t[at] = 2; return Err(()); }} }}");
        let _ = writeln!(code, "        let r = match rt::call_leaf(&mut self.c, leaf, first, c) {{ Ok(status) => Ok(status), Err(e) => {{ self.err = Some(e); Err(()) }} }};");
        let _ = writeln!(code, "        self.t[at] = rt::code_of(r);");
        let _ = writeln!(code, "        r");
        let _ = writeln!(code, "    }}");
        // The sinks brought up to date and published, then the observed
        // nodes.
        let _ = writeln!(
            code,
            "    fn sinks(&mut self, c: &mut dyn rt::CallBridge) -> Result<(), rt::Error> {{"
        );
        let _ = writeln!(code, "        let mut failure: Option<rt::Error> = None;");
        let _ = writeln!(code, "        for &d in SINKS.iter() {{ if self.up(d as usize, c).is_err() {{ let e = self.err.take(); if failure.is_none() {{ failure = e; }} }} }}");
        let _ = writeln!(code, "        for &d in SINKS.iter() {{ rt::publish(&mut self.c, &self.dc[d as usize], &DETACHED[d as usize]); }}");
        let _ = writeln!(code, "        for &d in OBSERVED.iter() {{ if self.up(d as usize, c).is_err() {{ let e = self.err.take(); if failure.is_none() {{ failure = e; }} }} }}");
        let _ = writeln!(code, "        failure.map_or(Ok(()), Err)");
        let _ = writeln!(code, "    }}");
        let _ = writeln!(code, "}}");
        let _ = writeln!(code, "}}");
        let _ = writeln!(code, "pub use __{}::{name};", name.to_lowercase());
        self.code = code;
        Ok(())
    }

    /// The detached node's table entry.
    fn detached_entry(&mut self, at: usize) -> Result<String, BehaviorTreeError> {
        let node = &self.compiled.detached.nodes[at];
        let mut arguments = Vec::new();
        for argument in &node.arguments {
            let source = match &argument.source {
                DetachedSource::Cell(None) => "rt::Src::None".to_string(),
                DetachedSource::Cell(Some(cell)) => format!("rt::Src::C({})", self.c(cell)?),
                DetachedSource::Computed(expr) => format!("rt::Src::E({})", self.e(expr)?),
            };
            arguments.push(format!(
                "rt::Arg {{ parameter: {}, optional: {}, source: {source} }}",
                uuid(argument.parameter),
                argument.optional
            ));
        }
        let mut outputs = Vec::new();
        for output in &node.outputs {
            let publish = match &output.publish {
                Some(key) => format!("Some({})", self.c(key)?),
                None => "None".to_string(),
            };
            outputs.push(format!(
                "rt::Out {{ port: {}, cell: {}, publish: {publish}, optional: {} }}",
                uuid(output.port),
                self.c(&output.cell)?,
                output.optional
            ));
        }
        let reads: Vec<String> = node.reads.iter().map(|at| at.to_string()).collect();
        let module = match node.module {
            Some(module) => format!("Some({})", uuid(module)),
            None => "None".to_string(),
        };
        let inline = match self.inline_of(at) {
            Some(path) => format!("Some({path} as rt::InlineFn)"),
            None => "None".to_string(),
        };
        Ok(format!(
            "rt::Detached {{ id: {}, function: {}, module: {module}, arguments: &[{}], outputs: &[{}], reads: &[{}], cells_only: {}, rewrites: {}, sink: {}, inline: {inline} }}",
            uuid(node.id),
            uuid(node.function),
            arguments.join(", "),
            outputs.join(", "),
            reads.join(", "),
            node.cells_only,
            node.rewrites,
            node.sink
        ))
    }

    /// The function the detached node `at` computes in place, if its
    /// arguments all read cells, none optional, and it outputs its return
    /// alone.
    fn inline_of(&self, at: usize) -> Option<String> {
        let node = &self.compiled.detached.nodes[at];
        let inlining = self.options.inlining.as_ref()?;
        let eligible = node.cells_only
            && node.outputs.len() == 1
            && node.outputs[0].port == _RET_PARAM_ID
            && node.arguments.len() <= INLINED_ARGUMENTS
            && node.arguments.iter().all(|argument| {
                !argument.optional && matches!(argument.source, DetachedSource::Cell(Some(_)))
            });
        if !eligible {
            return None;
        }
        let parameters: Vec<Uuid> = node.arguments.iter().map(|a| a.parameter).collect();
        inlining(node.function, &parameters)
    }

    /// `t{at}`, the node's tick recorded, and `n{at}`, its tick.
    fn node(&mut self, at: usize) -> Result<(), BehaviorTreeError> {
        let compiled = self.compiled;
        let id = compiled.ids[at];
        let op = &compiled.ops[at];
        if let Op::Leaf(leaf) = op {
            // A table entry, ticked by `leaf`.
            return self.leaf(at, leaf);
        }
        let children: Vec<usize> = compiled.children[at].to_vec();
        self.line(&format!(
            "    #[inline] fn t{at}(&mut self, c: &mut dyn rt::CallBridge) -> Result<rt::Status, ()> {{ let r = self.n{at}(c); self.t[{at}] = rt::code_of(r); r }}"
        ));
        self.line(&format!(
            "    fn n{at}(&mut self, c: &mut dyn rt::CallBridge) -> Result<rt::Status, ()> {{"
        ));
        self.line(&format!("        let first = !self.a[{at}];"));
        if let Some(pulls) = &compiled.pulls[at] {
            for pull in pulls.iter() {
                self.line(&format!("        self.up({pull}, c)?;"));
            }
        }
        let leaf_of = self.leaf_of.clone();
        let tick = |child: usize| match leaf_of[child] {
            Some(leaf) => format!("self.leaf({leaf}, c)?"),
            None => format!("self.t{child}(c)?"),
        };
        let one_child = |what: &str| -> Result<usize, String> {
            match children[..] {
                [child] => Ok(child),
                _ => Err(format!(
                    "        return Err(self.park(rt::needs_one_child({}, {})));",
                    raw(what),
                    uuid(id)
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
            Op::Timeout {
                seconds,
                t,
                started,
            } => match one_child("timeout") {
                Err(refusal) => self.line(&refusal),
                Ok(child) => {
                    let limit = self.arg(seconds)?;
                    let now = self.arg(t)?;
                    let since = self.get_or_unit(started)?;
                    let node = uuid(id);
                    self.line(&format!("        let limit = {limit};"));
                    self.line(&format!(
                        "        let limit = match rt::seconds(&limit) {{ Some(limit) => limit, None => return Err(self.park(rt::timeout_seconds({node}, &limit))) }};"
                    ));
                    self.line(&format!("        let now = {now};"));
                    self.line(&format!(
                        "        let now_seconds = match rt::clock_seconds(&now) {{ Some(now) => now, None => return Err(self.park(rt::timeout_clock({node}, &now))) }};"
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
                let node = uuid(id);
                match value {
                    Arg::Cell(CellRef::Local(cell)) => {
                        self.line(&format!("        match &self.c.l[{cell}] {{"));
                        self.line("            Some(rt::Value::Boolean(true)) => Ok(rt::Status::Success),");
                        self.line("            Some(rt::Value::Boolean(false)) => Ok(rt::Status::Failure),");
                        self.line(&format!(
                            "            other => {{ let e = rt::not_a_bool({node}, other.clone().unwrap_or(rt::Value::Unit)); Err(self.park(e)) }}"
                        ));
                        self.line("        }");
                    }
                    value => {
                        let value = self.arg(value)?;
                        self.line(&format!("        match {value} {{"));
                        self.line("            rt::Value::Boolean(true) => Ok(rt::Status::Success),");
                        self.line("            rt::Value::Boolean(false) => Ok(rt::Status::Failure),");
                        self.line(&format!("            other => Err(self.park(rt::not_a_bool({node}, other))),"));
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
                None => self.line(&format!("        Err(self.park(rt::no_outputs({})))", uuid(id))),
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
                            format!("rt::lend(&self.c.l[{at}])")
                        }
                        Arg::Cell(CellRef::Stored(slot)) => {
                            format!("rt::stored(&self.c.s[{}])", self.slot(slot)?)
                        }
                        Arg::Computed(expr) => {
                            format!(
                                "rt::local_with({}.value(&self.c).map_err(|e| self.park(e))?)",
                                self.e(expr)?
                            )
                        }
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
                    self.line(&format!(
                        "        self.c.l[{at}] = rt::cell_value(&cells[{k}].1);"
                    ));
                }
                self.line("        status.map_err(|e| self.park(e))");
            }
            Op::Leaf(_) => unreachable!("a leaf is ticked from its table entry"),
            Op::Missing(function) => self.line(&format!(
                "        Err(self.park(rt::function_not_found({})))",
                uuid(*function)
            )),
        }
        self.line("    }");
        Ok(())
    }

    fn leaf(&mut self, node: usize, leaf: &Leaf) -> Result<(), BehaviorTreeError> {
        // Computed in place, when the function answers these values.
        let eligible = leaf.ret.is_some()
            && leaf.activated.is_none()
            && leaf.arguments.len() <= INLINED_ARGUMENTS
            && leaf
                .arguments
                .iter()
                .all(|argument| !argument.optional && matches!(argument.source, Arg::Cell(_)));
        let inline = match (&self.options.inlining, eligible) {
            (Some(inlining), true) => {
                let parameters: Vec<Uuid> = leaf.arguments.iter().map(|a| a.parameter).collect();
                inlining(leaf.function, &parameters)
            }
            _ => None,
        };
        let inline = match inline {
            Some(path) => format!("Some({path} as rt::InlineFn)"),
            None => "None".to_string(),
        };
        // Called, from its table entry.
        let mut arguments = Vec::new();
        for argument in &leaf.arguments {
            let source = match &argument.source {
                Arg::Cell(cell) => format!("rt::Src::C({})", self.c(cell)?),
                Arg::Computed(expr) => format!("rt::Src::E({})", self.e(expr)?),
            };
            arguments.push(format!(
                "rt::Arg {{ parameter: {}, optional: {}, source: {source} }}",
                uuid(argument.parameter),
                argument.optional
            ));
        }
        let mut written = Vec::new();
        for (parameter, cell, optional) in &leaf.written {
            written.push(format!(
                "({}, {}, {optional})",
                uuid(*parameter),
                self.c(cell)?
            ));
        }
        let ret = match &leaf.ret {
            Some((cell, optional)) => format!("Some(({}, {optional}))", self.c(cell)?),
            None => "None".to_string(),
        };
        let activated = match leaf.activated {
            Some(parameter) => format!("Some({})", uuid(parameter)),
            None => "None".to_string(),
        };
        let pulls: Vec<String> = self.compiled.pulls[node]
            .iter()
            .flat_map(|pulls| pulls.iter())
            .map(|at| at.to_string())
            .collect();
        debug_assert_eq!(self.leaf_of[node], Some(self.leaves.len()));
        self.leaves.push(format!(
            "rt::Leaf {{ node: {node}, pulls: &[{}], module: {}, function: {}, arguments: &[{}], written: &[{}], ret: {ret}, activated: {activated}, inline: {inline} }}",
            pulls.join(", "),
            uuid(leaf.module),
            uuid(leaf.function),
            arguments.join(", "),
            written.join(", ")
        ));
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
