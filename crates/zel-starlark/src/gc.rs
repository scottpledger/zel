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

/// A process-wide, append-only table of host objects (providers, aspects, attribute descriptors,
/// ...) that Starlark refers to by position (`Value::Host(kind, id)`). Its entries hold
/// `Value`s, which would pin the `.bzl` modules that defined them forever. Registering the table
/// here lets the collector treat each entry as owned by whatever references its id: an entry
/// reachable only from unreachable modules is cleared together with them.
///
/// Ids stay stable: a cleared entry becomes a tombstone and is never reused.
pub trait HostRegistry: Send + Sync {
    /// Unique name of the table (registration is idempotent per name).
    fn name(&self) -> &'static str;
    /// The entry `v` refers to (e.g. `Host("aspect", "7")` -> 7), if it belongs to this table.
    fn resolve(&self, v: &Value) -> Option<usize>;
    /// Number of slots (including tombstones).
    fn slots(&self) -> usize;
    /// Pushes the values held by entry `id` (nothing for a tombstone). Values that are not
    /// listed merely look externally referenced, which keeps their modules alive.
    fn children(&self, id: usize, out: &mut Vec<Value>);
    /// Turns the entries into tombstones.
    fn clear(&self, ids: &[usize]);
}

static REGISTRIES: Mutex<Vec<&'static dyn HostRegistry>> = Mutex::new(Vec::new());

/// Makes a host table known to the collector (idempotent).
pub fn register_host_registry(r: &'static dyn HostRegistry) {
    let mut reg = REGISTRIES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !reg.iter().any(|x| x.name() == r.name()) {
        reg.push(r);
    }
}

/// Makes `module` known to the collector.
pub(crate) fn register_module(module: &Arc<ModuleEnv>) {
    let mut reg = MODULES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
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
    /// Entry `.1` of host table `.0` (not reference counted: it has no outside references).
    Entry(usize, usize),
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
            Hold::Entry(..) => 1,
        };
        n - 1
    }
}

#[derive(Default)]
struct Graph {
    index: HashMap<usize, usize>,
    entries: HashMap<(usize, usize), usize>,
    regs: Vec<&'static dyn HostRegistry>,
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

    fn entry_node(&mut self, reg: usize, id: usize) -> usize {
        if let Some(&i) = self.entries.get(&(reg, id)) {
            return i;
        }
        let i = self.holds.len();
        self.entries.insert((reg, id), i);
        self.holds.push(Hold::Entry(reg, id));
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
        for r in 0..self.regs.len() {
            if let Some(id) = self.regs[r].resolve(v) {
                let to = self.entry_node(r, id);
                self.edge(from, to);
            }
        }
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
            Entry(usize, usize),
        }
        let h = match &self.holds[i] {
            Hold::Module(a) => H::Module(a.clone()),
            Hold::Func(a) => H::Func(a.clone()),
            Hold::List(a) => H::List(a.clone()),
            Hold::Dict(a) => H::Dict(a.clone()),
            Hold::Struct(a) => H::Struct(a.clone()),
            Hold::Scope(a) => H::Scope(a.clone()),
            Hold::Entry(r, id) => H::Entry(*r, *id),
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
            H::Entry(r, id) => {
                let mut kids = Vec::new();
                self.regs[r].children(id, &mut kids);
                for k in &kids {
                    self.value(i, k);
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
    let _serial = COLLECTING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mods: Vec<Arc<ModuleEnv>> = {
        let mut reg = MODULES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reg.retain(|w| w.strong_count() > 0);
        reg.iter().filter_map(Weak::upgrade).collect()
    };
    if mods.is_empty() {
        return 0;
    }
    let mut g = Graph {
        regs: REGISTRIES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone(),
        ..Graph::default()
    };
    for r in 0..g.regs.len() {
        for id in 0..g.regs[r].slots() {
            g.entry_node(r, id);
        }
    }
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
        // An entry nothing in the module graph refers to may be referenced from anywhere else
        // (cached analysis results, ...): treat it as a root.
        let orphan_entry = matches!(g.holds[i], Hold::Entry(..)) && g.internal[i] == 0;
        if orphan_entry || g.opaque[i] || g.holds[i].external_candidates() > g.internal[i] {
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
    // Only entries that (transitively) hold a module are worth clearing: pure data pins nothing,
    // and leaving it alone avoids invalidating ids that something outside the graph may hold.
    let mut pins_module = vec![false; n];
    {
        let mut reverse: Vec<Vec<usize>> = vec![Vec::new(); n];
        for (from, targets) in g.edges.iter().enumerate() {
            for &t in targets {
                reverse[t].push(from);
            }
        }
        let mut stack: Vec<usize> = (0..n)
            .filter(|&i| matches!(g.holds[i], Hold::Module(_)))
            .collect();
        for &i in &stack {
            pins_module[i] = true;
        }
        while let Some(i) = stack.pop() {
            for &f in &reverse[i] {
                if !pins_module[f] {
                    pins_module[f] = true;
                    stack.push(f);
                }
            }
        }
    }
    // Break the cycles of everything unreachable: clear module globals and closure scopes, taking
    // the maps out first so the (possibly large) values drop after the locks are released.
    let mut taken_globals = Vec::new();
    let mut taken_scopes = Vec::new();
    let mut reclaimed = 0;
    let mut cleared: Vec<Vec<usize>> = vec![Vec::new(); g.regs.len()];
    for (i, (hold, _)) in g
        .holds
        .iter()
        .zip(&live)
        .enumerate()
        .filter(|(_, (_, l))| !**l)
    {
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
            Hold::Entry(r, id) if pins_module[i] => cleared[*r].push(*id),
            _ => {}
        }
    }
    for (r, ids) in cleared.iter().enumerate() {
        if !ids.is_empty() {
            g.regs[r].clear(ids);
            reclaimed += ids.len();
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
        let _serial = SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (weak, exports) = eval(SRC);
        drop(exports);
        assert!(weak.upgrade().is_some(), "cycle keeps the module alive");
        collect_unreachable_modules();
        assert!(weak.upgrade().is_none(), "collector must free the module");
    }

    #[test]
    fn module_with_live_function_is_kept_and_still_works() {
        let _serial = SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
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

    struct MockRegistry(Mutex<Vec<Option<Value>>>);

    static MOCK: MockRegistry = MockRegistry(Mutex::new(Vec::new()));

    impl HostRegistry for MockRegistry {
        fn name(&self) -> &'static str {
            "gc-test-mock"
        }
        fn resolve(&self, v: &Value) -> Option<usize> {
            match v {
                Value::Host(k, id) if k == "gc-test-mock" => id.parse().ok(),
                _ => None,
            }
        }
        fn slots(&self) -> usize {
            self.0.lock().unwrap().len()
        }
        fn children(&self, id: usize, out: &mut Vec<Value>) {
            if let Some(Some(v)) = self.0.lock().unwrap().get(id) {
                out.push(v.clone());
            }
        }
        fn clear(&self, ids: &[usize]) {
            let taken: Vec<_> = {
                let mut reg = self.0.lock().unwrap();
                ids.iter()
                    .filter_map(|&i| reg.get_mut(i).and_then(Option::take))
                    .collect()
            };
            drop(taken);
        }
    }

    /// Evaluates `SRC`, stores its function `f` in the mock table and binds the table id in the
    /// module's globals (the way `provider()`/`aspect()` values are bound).
    fn eval_with_registry_entry() -> (Weak<ModuleEnv>, usize, EvalContext) {
        register_host_registry(&MOCK);
        let mut ctx = EvalContext::default();
        ctx.eval_str(SRC).unwrap();
        let f = ctx.globals.get("f").unwrap().clone();
        let id = {
            let mut reg = MOCK.0.lock().unwrap();
            reg.push(Some(f));
            reg.len() - 1
        };
        ctx.globals.insert(
            "handle".into(),
            Value::Host("gc-test-mock".into(), id.to_string()),
        );
        ctx.eval_str("synced = 1").unwrap();
        let weak = Arc::downgrade(&ctx.module_env);
        (weak, id, ctx)
    }

    #[test]
    fn registry_entry_owned_by_unreachable_module_is_cleared_with_it() {
        let _serial = SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (weak, id, ctx) = eval_with_registry_entry();
        drop(ctx);
        collect_unreachable_modules();
        assert!(
            weak.upgrade().is_none(),
            "the registry must not pin the module"
        );
        assert!(MOCK.0.lock().unwrap()[id].is_none(), "entry is a tombstone");
    }

    #[test]
    fn registry_entry_of_live_module_is_kept() {
        let _serial = SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (weak, id, ctx) = eval_with_registry_entry();
        collect_unreachable_modules();
        assert!(weak.upgrade().is_some());
        assert!(MOCK.0.lock().unwrap()[id].is_some());
        drop(ctx);
        collect_unreachable_modules();
        assert!(MOCK.0.lock().unwrap()[id].is_none());
    }

    #[test]
    fn registry_entry_without_references_is_never_cleared() {
        let _serial = SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        register_host_registry(&MOCK);
        let id = {
            let mut reg = MOCK.0.lock().unwrap();
            reg.push(Some(Value::Int(1.into())));
            reg.len() - 1
        };
        collect_unreachable_modules();
        assert!(
            MOCK.0.lock().unwrap()[id].is_some(),
            "may be referenced from outside the graph"
        );
    }

    #[test]
    fn entry_loaded_into_a_live_module_survives_its_defining_module() {
        let _serial = SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (weak_m, id, ctx_m) = eval_with_registry_entry();
        // Another module that `load()`ed the handle: its globals now hold the id too.
        let mut ctx_n = EvalContext::default();
        ctx_n.globals.insert(
            "handle".into(),
            Value::Host("gc-test-mock".into(), id.to_string()),
        );
        ctx_n.eval_str("synced = 1").unwrap();
        drop(ctx_m);
        collect_unreachable_modules();
        assert!(
            MOCK.0.lock().unwrap()[id].is_some(),
            "a live importer keeps the entry"
        );
        assert!(
            weak_m.upgrade().is_some(),
            "and, through it, the defining module"
        );
        drop(ctx_n);
        collect_unreachable_modules();
        assert!(MOCK.0.lock().unwrap()[id].is_none());
        assert!(weak_m.upgrade().is_none());
    }

    #[test]
    fn pure_data_entry_of_an_unreachable_module_is_left_alone() {
        let _serial = SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        register_host_registry(&MOCK);
        let id = {
            let mut reg = MOCK.0.lock().unwrap();
            reg.push(Some(Value::Int(7.into())));
            reg.len() - 1
        };
        let mut ctx = EvalContext::default();
        ctx.eval_str(SRC).unwrap();
        ctx.globals.insert(
            "handle".into(),
            Value::Host("gc-test-mock".into(), id.to_string()),
        );
        ctx.eval_str("synced = 1").unwrap();
        let weak = Arc::downgrade(&ctx.module_env);
        drop(ctx);
        collect_unreachable_modules();
        assert!(weak.upgrade().is_none(), "the module itself is reclaimed");
        assert!(
            MOCK.0.lock().unwrap()[id].is_some(),
            "an entry that holds no module pins nothing and may be referenced from outside"
        );
    }
}
