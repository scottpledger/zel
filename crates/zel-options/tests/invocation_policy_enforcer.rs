//! `InvocationPolicyEnforcer` / `InvocationPolicyParser` behavior (Bazel 9.3.2).

use zel_options::{InvocationPolicy, ParsedCommandOptions};

fn enforce(command: &str, args: &[&str], policy: &str) -> Result<ParsedCommandOptions, String> {
    let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    let mut parsed = ParsedCommandOptions::parse_for_command(command, &args).unwrap();
    let policy = InvocationPolicy::parse(policy).map_err(|e| e.message)?;
    parsed
        .apply_invocation_policy(&policy, command)
        .map_err(|e| e.message)?;
    Ok(parsed)
}

fn set(flag: &str, value: &str, behavior: &str) -> String {
    format!(
        r#"flag_policies {{ flag_name: "{flag}" set_value {{ flag_value: "{value}" behavior: {behavior} }} }}"#
    )
}

#[test]
fn only_the_last_policy_per_flag_is_enforced() {
    let p = format!(
        "{} {}",
        set("compilation_mode", "dbg", "FINAL_VALUE_IGNORE_OVERRIDES"),
        set("compilation_mode", "opt", "FINAL_VALUE_IGNORE_OVERRIDES")
    );
    let parsed = enforce("build", &[], &p).unwrap();
    assert_eq!(parsed.compilation_mode, "opt");
    // Dropping the earlier policy means its error does not fire either.
    let p = format!(
        r#"flag_policies {{ flag_name: "compilation_mode" set_value {{ behavior: ALLOW_OVERRIDES }} }} {}"#,
        set("compilation_mode", "opt", "ALLOW_OVERRIDES")
    );
    assert!(enforce("build", &[], &p).is_ok());
}

#[test]
fn set_value_validation() {
    let e = enforce(
        "build",
        &[],
        r#"flag_policies { flag_name: "compilation_mode" set_value { behavior: ALLOW_OVERRIDES } }"#,
    )
    .unwrap_err();
    assert_eq!(
        e,
        "SetValue operation from invocation policy for option '--compilation_mode' does not have a value"
    );
    let e = enforce(
        "build",
        &[],
        r#"flag_policies { flag_name: "compilation_mode" set_value { flag_value: "a" flag_value: "b" behavior: ALLOW_OVERRIDES } }"#,
    )
    .unwrap_err();
    assert!(e.contains(
        "sets multiple values for option '--compilation_mode' which does not allow multiple values"
    ));
    let e = enforce("build", &[], r#"flag_policies { flag_name: "compilation_mode" set_value { flag_value: "opt" behavior: UNDEFINED } }"#)
        .unwrap_err();
    assert!(e.starts_with("SetValue operation from invocation policy for has an undefined behavior: flag_name: \"compilation_mode\""), "{e}");
    let e = enforce(
        "build",
        &[],
        r#"flag_policies { flag_name: "compilation_mode" set_value { flag_value: "opt" } }"#,
    )
    .unwrap_err();
    assert!(e.contains("undefined behavior"), "{e}");
    let e = enforce(
        "build",
        &[],
        r#"flag_policies { flag_name: "compilation_mode" }"#,
    )
    .unwrap_err();
    assert_eq!(
        e,
        "Flag policy for flag 'compilation_mode' does not have an operation"
    );
}

#[test]
fn config_is_rejected_even_for_other_commands() {
    let e = enforce(
        "build",
        &[],
        r#"flag_policies { flag_name: "config" commands: "query" set_value { flag_value: "x" behavior: APPEND } }"#,
    )
    .unwrap_err();
    assert!(
        e.starts_with("Invocation policy is applied after --config expansion"),
        "{e}"
    );
    assert!(
        e.contains("Please remove the following policy : flag_name: \"config\""),
        "{e}"
    );
}

#[test]
fn flags_not_valid_for_the_command_are_ignored() {
    // `test_output` only exists for `test` and its descendants.
    let p = set("test_output", "all", "FINAL_VALUE_IGNORE_OVERRIDES");
    assert!(enforce("build", &[], &p).is_ok());
    let parsed = enforce("test", &[], &p).unwrap();
    assert_eq!(parsed.test_output, "all");
}

#[test]
fn throw_on_override_appends_custom_message() {
    let e = enforce(
        "build",
        &["-c", "dbg"],
        r#"flag_policies { flag_name: "compilation_mode" set_value { flag_value: "opt" behavior: FINAL_VALUE_THROW_ON_OVERRIDE } custom_error_message: "no." }"#,
    )
    .unwrap_err();
    assert_eq!(
        e,
        "User set a value for option '--compilation_mode' which is not permitted by the invocation policy. This flag value will always be overridden to [opt]. no."
    );
}

#[test]
fn policy_on_expansion_flag_is_transferred_to_children() {
    // `--remote_download_minimal` expands to `--remote_download_outputs=minimal`.
    let parsed = enforce(
        "build",
        &[],
        &set(
            "remote_download_minimal",
            "1",
            "FINAL_VALUE_IGNORE_OVERRIDES",
        ),
    )
    .unwrap();
    assert_eq!(parsed.get_str("remote_download_outputs"), Some("minimal"));
}

#[test]
fn allow_and_disallow_values_on_expansion_flags_are_rejected() {
    let e = enforce(
        "build",
        &[],
        r#"flag_policies { flag_name: "remote_download_minimal" allow_values { allowed_values: "1" } }"#,
    )
    .unwrap_err();
    assert_eq!(
        e,
        "Allow_Values on expansion flags like remote_download_minimal is not allowed."
    );
    let e = enforce(
        "build",
        &[],
        r#"flag_policies { flag_name: "remote_download_minimal" disallow_values { disallowed_values: "1" } }"#,
    )
    .unwrap_err();
    assert_eq!(
        e,
        "Disallow_Values on expansion flags like remote_download_minimal is not allowed."
    );
}

#[test]
fn parse_is_strict() {
    // Padded base64 that is not a valid message is an error, not a fall-through to text.
    let e = InvocationPolicy::parse("/////w==").unwrap_err();
    assert!(e
        .message
        .starts_with("Malformed value of --invocation_policy: "));
    // Unpadded base64 is not base64 to Guava: it is parsed as text and rejected.
    assert!(InvocationPolicy::parse("Cg0").is_err());
    // `config_policies` is not a field of Bazel's message.
    assert!(InvocationPolicy::parse(r#"config_policies { name: "x" }"#).is_err());
    // Binary field 3 is an unknown field and ignored.
    assert!(InvocationPolicy::parse("GgA=").is_ok());
}

#[test]
fn strategy_policy_is_retained() {
    let p = InvocationPolicy::parse(
        r#"strategy_policy {
            mnemonic_policy { default_allowlist: "local" strategy_allowlist { mnemonic: "CppCompile" strategy: "sandboxed" } }
            dynamic_local_policy { default_allowlist: "worker" }
            dynamic_remote_policy { default_allowlist: "remote" }
        }"#,
    )
    .unwrap();
    let sp = &p.strategy_policy;
    assert_eq!(sp.mnemonic_policy.default_allowlist, vec!["local"]);
    assert_eq!(sp.dynamic_local_policy.default_allowlist, vec!["worker"]);
    assert_eq!(sp.dynamic_remote_policy.default_allowlist, vec!["remote"]);
    let ids: Vec<String> = ["local", "sandboxed", "remote"].map(String::from).to_vec();
    assert_eq!(
        sp.mnemonic_policy.apply("CppCompile", &ids),
        vec!["sandboxed"]
    );
    assert_eq!(sp.mnemonic_policy.apply("Other", &ids), vec!["local"]);
    assert_eq!(
        p.strategy_policy.dynamic_remote_policy.apply_default(&ids),
        vec!["remote"]
    );
    // The empty policy allows everything.
    assert_eq!(
        InvocationPolicy::default()
            .strategy_policy
            .mnemonic_policy
            .apply("X", &ids),
        ids
    );
}

#[test]
fn binary_strategy_policy_roundtrip() {
    // InvocationPolicy { strategy_policy { mnemonic_policy { default_allowlist: "local" } } }
    let mp = [0x0a, 0x05, b'l', b'o', b'c', b'a', b'l'];
    let mut sp = vec![0x0a, mp.len() as u8];
    sp.extend_from_slice(&mp);
    let mut msg = vec![0x12, sp.len() as u8];
    msg.extend_from_slice(&sp);
    let b64 = {
        const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut s = String::new();
        for c in msg.chunks(3) {
            let n = (c[0] as u32) << 16
                | (*c.get(1).unwrap_or(&0) as u32) << 8
                | *c.get(2).unwrap_or(&0) as u32;
            for i in 0..4 {
                if i <= c.len() {
                    s.push(T[(n >> (18 - 6 * i) & 63) as usize] as char);
                } else {
                    s.push('=');
                }
            }
        }
        s
    };
    let p = InvocationPolicy::parse(&b64).unwrap();
    assert_eq!(
        p.strategy_policy.mnemonic_policy.default_allowlist,
        vec!["local"]
    );
}
