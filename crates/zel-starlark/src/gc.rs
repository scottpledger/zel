//! Reclaims `.bzl` module environments that are only kept alive by reference cycles.
//!
//! Every top-level `def`/`lambda` holds an `Arc<ModuleEnv>` to the module it was defined in, and
//! the module's globals hold the function: a cycle that plain reference counting never frees.
//! Bazel's JVM collects such cycles; here a daemon would retain the complete heap (globals, ASTs)
//! of every `.bzl` file it ever evaluated.
//!
//! [`collect_unreachable_modules`] is a trial-deletion cycle collector restricted to the object
//! graph rooted at the registered modules: it counts, for every module / function / container /
//! closure scope, the references coming from inside that graph, and treats every node with more
//! strong references than that as externally referenced (live). References it cannot see (depsets,
//! host objects, ...) simply look external, so the collector only ever errs towards keeping data.
//! Unreachable modules get their globals cleared, which breaks the cycles.

use crate::syntax::ast::{Expr, ModuleEnv, Scope, UserFunctionDef};
use crate::types::dict::StarlarkDict;
use crate::types::list::StarlarkList;
use crate::types::struct_value::StructValue;
use crate::types::value::Value;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};

static MODULES: Mutex<Vec<Weak<ModuleEnv>>> = Mutex::new(Vec::new());

/// Makes `module` known to the collector.
pub(crate) fn register_module(module: &Arc<ModuleEnv>) {
    let mut reg = MODULES.lock().unwrap_or_else(|e| e.into_inner());
    // Keep the registry from growing without bound between collections.
    if reg.len() >= 4096 && reg.len().is_power_of_two() {
        reg.retain(|w| w.strong_count() > 0);
    }
    reg.push(Arc::downgrade(module));
}

enum Hold {
    Module(Arc<ModuleEnv>),
    Func(Arc<UserFunctionDef>),
    List(Arc<Mutex<StarlarkList>>),
    Dict(Arc<Mutex<StarlarkDict>>),
    Struct(Arc<StructValue>),
    Scope(Scope),
}

impl Hold {
    /// Strong references to the node, not counting this hold.
    fn external_candidates(&self) -> usize {
        let n = match self {
            Hold::Module(a) => Arc::strong_count(a),
            Hold::Func(a) => Arc::strong_count(a),
            Hold::List(a) => Arc::strong_count(a),
            Hold::Dict(a) => Arc::strong_count(a),
            Hold::Struct(a) => Arc::strong_count(a),
            Hold::Scope(a) => Arc::strong_count(a),
        };
        n - 1
    }
}

#[derive(Default)]
struct Graph {
    index: HashMap<usize, usize>,
    holds: Vec<Hold>,
    edges: Vec<Vec<usize>>,
    internal: Vec<usize>,
    /// Nodes whose contents could not be inspected (lock contention): treated as live.
    opaque: Vec<bool>,
    queue: Vec<usize>,
}

impl Graph {
    /// Returns the node of `key`, creating it from `make` on first sight.
    fn node(&mut self, key: usize, make: impl FnOnce() -> Hold) -> usize {
        if let Some(&i) = self.index.get(&key) {
            return i;
        }
        let i = self.holds.len();
        self.index.insert(key, i);
        self.holds.push(make());
        self.edges.push(Vec::new());
        self.internal.push(0);
        self.opaque.push(false);
        self.queue.push(i);
        i
    }

    fn edge(&mut self, from: usize, to: usize) {
        self.edges[from].push(to);
        self.internal[to] += 1;
    }

    fn value(&mut self, from: usize, v: &Value) {
        match v {
            Value::UserFunction(f) => {
                let to = self.node(Arc::as_ptr(f) as usize, || Hold::Func(f.clone()));
                self.edge(from, to);
            }
            Value::List(l) => {
                let to = self.node(Arc::as_ptr(l) as *const () as usize, || {
                    Hold::List(l.clone())
                });
                self.edge(from, to);
            }
            Value::Dict(d) => {
                let to = self.node(Arc::as_ptr(d) as *const () as usize, || {
                    Hold::Dict(d.clone())
                });
                self.edge(from, to);
            }
            Value::Struct(s) => {
                let to = self.node(Arc::as_ptr(s) as usize, || Hold::Struct(s.clone()));
                self.edge(from, to);
            }
            Value::Tuple(items) => {
                for i in items {
                    self.value(from, i);
                }
            }
            Value::ProviderInstance { fields, .. } => {
                for i in fields.values() {
                    self.value(from, i);
                }
            }
            _ => {}
        }
    }

    fn scan(&mut self, i: usize) {
        // Collect children first: `self.value` needs `&mut self` while the node's data is borrowed
        // through a clone of its (cheap) handle.
        enum H {
            Module(Arc<ModuleEnv>),
            Func(Arc<UserFunctionDef>),
            List(Arc<Mutex<StarlarkList>>),
            Dict(Arc<Mutex<StarlarkDict>>),
            Struct(Arc<StructValue>),
            Scope(Scope),
        }
        let h = match &self.holds[i] {
            Hold::Module(a) => H::Module(a.clone()),
            Hold::Func(a) => H::Func(a.clone()),
            Hold::List(a) => H::List(a.clone()),
            Hold::Dict(a) => H::Dict(a.clone()),
            Hold::Struct(a) => H::Struct(a.clone()),
            Hold::Scope(a) => H::Scope(a.clone()),
        };
        // The temporary clones above are accounted for in `external_candidates` only through the
        // hold, so release them before counts are read (they are dropped at the end of this fn,
        // and counts are read after the whole scan).
        match h {
            H::Module(m) => match m.globals.try_lock() {
                Ok(g) => {
                    for v in g.values() {
                        self.value(i, v);
                    }
                }
                Err(_) => self.opaque[i] = true,
            },
            H::Func(f) => {
                if let Some(m) = &f.module {
                    let to = self.node(Arc::as_ptr(m) as usize, || Hold::Module(m.clone()));
                    self.edge(i, to);
                }
                for s in &f.closure.scopes {
                    let to = self.node(Arc::as_ptr(s) as *const () as usize, || {
                        Hold::Scope(s.clone())
                    });
                    self.edge(i, to);
                }
                for p in &f.params {
                    if let Some(Expr::Literal(v)) = &p.default {
                        self.value(i, v);
                    }
                }
            }
            H::List(l) => match l.try_lock() {
                Ok(l) => {
                    for v in &l.elements {
                        self.value(i, v);
                    }
                }
                Err(_) => self.opaque[i] = true,
            },
            H::Dict(d) => match d.try_lock() {
                Ok(d) => {
                    for (_, v) in &d.entries {
                        self.value(i, v);
                    }
                }
                Err(_) => self.opaque[i] = true,
            },
            H::Struct(s) => {
                for v in s.fields.values() {
                    self.value(i, v);
                }
            }
            H::Scope(s) => match s.try_lock() {
                Ok(s) => {
                    for v in s.values() {
                        self.value(i, v);
                    }
                }
                Err(_) => self.opaque[i] = true,
            },
        }
    }
}

/// Clears the globals of every registered module that nothing outside the module graph can reach
/// any more. Returns how many modules were reclaimed.
pub fn collect_unreachable_modules() -> usize {
    // Concurrent collections would see each other's temporary references as external ones.
    static COLLECTING: Mutex<()> = Mutex::new(());
    let _serial = COLLECTING.lock().unwrap_or_else(|e| e.into_inner());
    let mods: Vec<Arc<ModuleEnv>> = {
        let mut reg = MODULES.lock().unwrap_or_else(|e| e.into_inner());
        reg.retain(|w| w.strong_count() > 0);
        reg.iter().filter_map(Weak::upgrade).collect()
    };
    if mods.is_empty() {
        return 0;
    }
    let mut g = Graph::default();
    for m in &mods {
        g.node(Arc::as_ptr(m) as usize, || Hold::Module(m.clone()));
    }
    // `mods` itself holds one more reference per module; release it before counting.
    drop(mods);
    while let Some(i) = g.queue.pop() {
        g.scan(i);
    }
    let n = g.holds.len();
    let mut live = vec![false; n];
    let mut stack = Vec::new();
    for (i, is_live) in live.iter_mut().enumerate() {
        if g.opaque[i] || g.holds[i].external_candidates() > g.internal[i] {
            *is_live = true;
            stack.push(i);
        }
    }
    while let Some(i) = stack.pop() {
        for &t in &g.edges[i] {
            if !live[t] {
                live[t] = true;
                stack.push(t);
            }
        }
    }
    // Break the cycles of everything unreachable: clear module globals and closure scopes, taking
    // the maps out first so the (possibly large) values drop after the locks are released.
    let mut taken_globals = Vec::new();
    let mut taken_scopes = Vec::new();
    let mut reclaimed = 0;
    for (hold, _) in g.holds.iter().zip(&live).filter(|(_, l)| !**l) {
        match hold {
            Hold::Module(m) => {
                if let Ok(mut globals) = m.globals.try_lock() {
                    taken_globals.push(std::mem::take(&mut *globals));
                    reclaimed += 1;
                }
            }
            Hold::Scope(s) => {
                if let Ok(mut scope) = s.try_lock() {
                    taken_scopes.push(std::mem::take(&mut *scope));
                }
            }
            _ => {}
        }
    }
    drop(g);
    drop(taken_globals);
    drop(taken_scopes);
    reclaimed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::EvalContext;

    fn eval(src: &str) -> (Weak<ModuleEnv>, Keep) {
        let mut ctx = EvalContext::default();
        ctx.eval_str(src).unwrap();
        let weak = Arc::downgrade(&ctx.module_env);
        let exports = ctx.globals.clone();
        (weak, Keep(exports))
    }
    pub struct Keep(pub std::collections::BTreeMap<String, Value>);

    /// The collector is process-wide: a collection in one test may legitimately reclaim another
    /// test's already-unreferenced module, so these tests must not interleave.
    static SERIAL: Mutex<()> = Mutex::new(());

    const SRC: &str = "BIG = [i for i in range(1000)]\ndef f(x):\n    return g(x)\ndef g(x):\n    return x + len(BIG)\nh = lambda y: f(y)\n";

    #[test]
    fn unreferenced_module_cycle_is_reclaimed() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (weak, exports) = eval(SRC);
        drop(exports);
        assert!(weak.upgrade().is_some(), "cycle keeps the module alive");
        collect_unreachable_modules();
        assert!(weak.upgrade().is_none(), "collector must free the module");
    }

    #[test]
    fn module_with_live_function_is_kept_and_still_works() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (weak, exports) = eval(SRC);
        collect_unreachable_modules();
        let module = weak
            .upgrade()
            .expect("function export keeps the module alive");
        drop(module);
        // The function is still callable after a collection.
        let f = exports.0.get("f").unwrap().clone();
        let mut ctx = EvalContext::default();
        ctx.globals.insert("f".into(), f);
        ctx.eval_str("r = f(1)").unwrap();
        assert_eq!(ctx.globals.get("r"), Some(&Value::Int(1001.into())));
        drop(ctx);
        drop(exports);
        collect_unreachable_modules();
        assert!(weak.upgrade().is_none());
    }
}
