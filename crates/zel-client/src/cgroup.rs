//! Linux `--experimental_cgroup_parent` / `--experimental_run_in_user_cgroup` support, following
//! Bazel's `daemonize` helper (`src/main/tools/daemonize.cc`).

use std::fs;
use std::io::Write;
use std::path::Path;

/// `ShellEscape`: wraps the argument in double quotes, escaping `\`, `$`, `"` and `` ` ``.
pub(crate) fn shell_escape(arg: &str) -> String {
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    for c in arg.chars() {
        if matches!(c, '\\' | '$' | '"' | '`') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

/// `WriteSystemdWrapper`: the script run by `systemd-run` that replaces itself with the server.
pub(crate) fn systemd_wrapper_script(exe: &str, argv0: &str, args: &[String]) -> String {
    let mut s = format!(
        "#!/bin/bash\nexec -a {} {}",
        shell_escape(argv0),
        shell_escape(exe)
    );
    for a in args {
        s.push(' ');
        s.push_str(&shell_escape(a));
    }
    s
}

/// The `cgroup.procs` files of `cgroup_path` under every `cgroup`/`cgroup2` mount listed in
/// `/proc/self/mounts`-formatted `mounts`.
pub(crate) fn cgroup_procs_paths(mounts: &str, cgroup_path: &str) -> Vec<String> {
    mounts
        .lines()
        .filter_map(|line| {
            let mut it = line.split(' ');
            let _dev = it.next()?;
            let file = it.next()?;
            let vfstype = it.next()?;
            matches!(vfstype, "cgroup" | "cgroup2")
                .then(|| format!("{file}{cgroup_path}/cgroup.procs"))
        })
        .collect()
}

/// `MoveToCgroup`: moves `pid` into `cgroup_path` on every discovered cgroup hierarchy. Failures
/// fall back to running without that cgroup.
pub(crate) fn move_to_cgroup(pid: u32, cgroup_path: &str) {
    // Without mount information the server simply keeps running without the requested cgroup.
    let Ok(mounts) = fs::read_to_string("/proc/self/mounts") else {
        return;
    };
    for procs in cgroup_procs_paths(&mounts, cgroup_path) {
        let res = fs::OpenOptions::new()
            .write(true)
            .open(&procs)
            .and_then(|mut f| write!(f, "{pid}"));
        if res.is_err() {
            // Matches daemonize's debug-only "Falling back to running without cgroups".
            continue;
        }
    }
}

/// Whether `systemd-run --user --scope` works here (it needs e.g. a user DBus session).
pub(crate) fn systemd_run_usable() -> bool {
    let path = Path::new("/usr/bin/systemd-run");
    if !path.exists() {
        return false;
    }
    std::process::Command::new(path)
        .args(["--user", "--scope", "--", "/bin/true"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_escape_quotes_special_characters() {
        assert_eq!(shell_escape(r#"a"b$c`d\e"#), r#""a\"b\$c\`d\\e""#);
    }

    #[test]
    fn wrapper_script_execs_server_with_escaped_args() {
        let s = systemd_wrapper_script(
            "/bin/zel",
            "/bin/zel",
            &["--a=$x".to_string(), "b c".to_string()],
        );
        assert_eq!(
            s,
            "#!/bin/bash\nexec -a \"/bin/zel\" \"/bin/zel\" \"--a=\\$x\" \"b c\""
        );
    }

    #[test]
    fn procs_paths_cover_cgroup_v1_and_v2_mounts() {
        let mounts = "proc /proc proc rw 0 0\n\
                      cgroup2 /sys/fs/cgroup cgroup2 rw 0 0\n\
                      cgroup /sys/fs/cgroup/cpu cgroup rw,cpu 0 0\n";
        assert_eq!(
            cgroup_procs_paths(mounts, "/user.slice/bazel"),
            vec![
                "/sys/fs/cgroup/user.slice/bazel/cgroup.procs",
                "/sys/fs/cgroup/cpu/user.slice/bazel/cgroup.procs"
            ]
        );
    }
}
