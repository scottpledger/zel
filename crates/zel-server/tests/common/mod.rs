use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub fn local_registry() -> &'static Path {
    static REG: OnceLock<PathBuf> = OnceLock::new();
    REG.get_or_init(|| {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let dir = std::env::temp_dir().join(format!("zel-test-registry-{}", std::process::id()));
        if dir.exists() {
            std::fs::remove_dir_all(&dir).expect("failed to remove stale test registry");
        }
        let script = root.join("scripts/make_vendored_registry.py");
        let ok = ["python3", "python"].iter().any(|python| {
            std::process::Command::new(python)
                .arg(&script)
                .arg(&dir)
                .status()
                .is_ok_and(|status| status.success())
        });
        assert!(
            ok,
            "python3 or python is required to build the test registry"
        );
        dir
    })
}
