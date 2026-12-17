//! Shared pieces of Bazel's `CommandHelper` used by `genrule`, `ctx.actions.run_shell` and
//! `ctx.resolve_command`: shell selection and long-command script spilling thresholds.

use std::collections::BTreeMap;

/// `CommandHelper.maxCommandLength`: commands longer than this are spilled into a script file
/// (64,000 characters, or 8,000 on Windows). Selected by the *execution* OS.
pub fn max_command_length_for_os(os: &str) -> usize {
    if os.eq_ignore_ascii_case("windows") {
        8_000
    } else {
        64_000
    }
}

/// Whether `command` has to be written to a script instead of being passed to `-c`, for an action
/// executing on a Windows (`exec_is_windows`) or non-Windows execution platform.
pub fn needs_script(command: &str, exec_is_windows: bool) -> bool {
    let max = if exec_is_windows {
        max_command_length_for_os("windows")
    } else {
        max_command_length_for_os("linux")
    };
    // Java `String.length()` counts UTF-16 code units, which is what Bazel compares.
    command.encode_utf16().count() > max
}

/// `CommandHelper` shell selection: `requires-darwin` forces `/bin/bash` (the command runs on a
/// macOS executor), otherwise `--shell_executable`, then `BAZEL_SH`, then the OS default.
pub fn resolve_shell(
    explicit_shell: Option<&str>,
    execution_requirements: &BTreeMap<String, String>,
) -> String {
    resolve_shell_with(
        explicit_shell,
        execution_requirements,
        std::env::var("BAZEL_SH").ok().as_deref(),
        std::env::consts::OS,
    )
}

pub fn resolve_shell_with(
    explicit_shell: Option<&str>,
    execution_requirements: &BTreeMap<String, String>,
    bazel_sh: Option<&str>,
    os: &str,
) -> String {
    if execution_requirements.contains_key("requires-darwin") {
        return "/bin/bash".to_string();
    }
    zel_util::action_env::resolve_shell_executable(explicit_shell, bazel_sh, os)
}

/// Content of the script a spilled command is written to.
pub fn script_content(shell: &str, command: &str) -> String {
    format!("#!{shell}\n{command}\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits() {
        assert_eq!(max_command_length_for_os("linux"), 64_000);
        assert_eq!(max_command_length_for_os("windows"), 8_000);
        let cmd = "x".repeat(9_000);
        assert!(needs_script(&cmd, true));
        assert!(!needs_script(&cmd, false));
        // 40,000 emoji are 40,000 scalars but 80,000 UTF-16 units.
        assert!(needs_script(&"\u{1F600}".repeat(40_000), false));
    }

    #[test]
    fn shell_precedence() {
        let none = BTreeMap::new();
        let darwin: BTreeMap<String, String> =
            [("requires-darwin".to_string(), String::new())].into();
        assert_eq!(
            resolve_shell_with(Some("/bin/zsh"), &none, Some("/x/bash"), "linux"),
            "/bin/zsh"
        );
        assert_eq!(
            resolve_shell_with(None, &none, Some("/x/bash"), "linux"),
            "/x/bash"
        );
        assert_eq!(resolve_shell_with(None, &none, None, "linux"), "/bin/bash");
        assert_eq!(
            resolve_shell_with(Some("/bin/zsh"), &darwin, Some("/x/bash"), "linux"),
            "/bin/bash"
        );
    }
}
