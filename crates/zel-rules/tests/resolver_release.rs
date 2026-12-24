//! Own test binary: the test clears the process-wide analysis object table, which would race with
//! other tests analysing targets in the same process.

use std::sync::Arc;
use zel_analysis::BuildConfigurationKey;
use zel_cmdline::Label;
use zel_packages::{LoaderConfig, PackageLoader, SimpleRepoResolver};
use zel_rules::{AnalysisConfig, TargetResolver};
use zel_vfs::{FileSystem, InMemoryFileSystem, PathFragment};

fn write(fs: &InMemoryFileSystem, root: &PathFragment, rel: &str, content: &str) {
    let p = root.get_relative_str(rel);
    if let Some(parent) = p.parent_directory() {
        fs.create_directory_and_parents(&parent).unwrap();
    }
    fs.write_file(&p, content.as_bytes()).unwrap();
}

/// A configured target must not outlive its resolver once the analysis state is released: actions'
/// deferred `Args` snapshots, rule contexts and providers all reach back to the resolver, and the
/// resolver caches every target, so without `release_analysis_state` the whole analysis stays
/// alive for the life of the server.
#[test]
fn releasing_the_resolver_frees_configured_targets() {
    let fs = Arc::new(InMemoryFileSystem::default());
    let root = PathFragment::create("/ws");
    fs.create_directory_and_parents(&root).unwrap();
    write(
        &fs,
        &root,
        "defs.bzl",
        r#"
def _fmt(s):
    return "--src=" + s

def _fmt_file(f):
    return "--dep=" + f.path

def _impl(ctx):
    out = ctx.actions.declare_file(ctx.label.name + ".out")
    args = ctx.actions.args()
    args.add_all(ctx.attr.srcs, map_each = _fmt)
    args.add_all(depset(transitive = [d[DefaultInfo].files for d in ctx.attr.deps]), map_each = _fmt_file)
    args.add(out)
    ctx.actions.run_shell(
        outputs = [out],
        inputs = depset(transitive = [d[DefaultInfo].files for d in ctx.attr.deps]),
        command = "touch $1",
        arguments = [args],
    )
    return [DefaultInfo(files = depset([out]))]

my_rule = rule(
    implementation = _impl,
    attrs = {
        "srcs": attr.string_list(),
        "deps": attr.label_list(),
    },
)
"#,
    );
    write(
        &fs,
        &root,
        "BUILD",
        "load(\":defs.bzl\", \"my_rule\")\nmy_rule(name = \"a\", srcs = [\"x\"])\nmy_rule(name = \"b\", srcs = [\"y\"], deps = [\":a\"])\n",
    );
    let lc = LoaderConfig::new(
        fs as Arc<dyn FileSystem>,
        Arc::new(SimpleRepoResolver::new(root)),
    );
    let r = TargetResolver::new(PackageLoader::new(lc), AnalysisConfig::new());
    let cfg = BuildConfigurationKey::target("k8", "fastbuild");
    let b = r
        .analyze(&Label::parse_canonical("//:b").unwrap(), &cfg)
        .unwrap();
    let a = r
        .analyze(&Label::parse_canonical("//:a").unwrap(), &cfg)
        .unwrap();
    let (weak_a, weak_b) = (Arc::downgrade(&a), Arc::downgrade(&b));
    // Lower the actions (materializes the deferred `Args` snapshots, which hold the resolver) and
    // fill the reachability cache, as a build does.
    for ct in [&a, &b] {
        for action in &ct.typed_actions {
            let _ = action.command_line();
        }
    }
    let _ = r.reachable_targets(std::slice::from_ref(&b));
    drop((a, b));
    zel_analysis::objects::clear_all();
    r.release_analysis_state();
    drop(r);
    assert!(weak_b.upgrade().is_none(), "//:b leaked");
    assert!(weak_a.upgrade().is_none(), "//:a leaked");
}
