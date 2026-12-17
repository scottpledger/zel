//! Wire round-trip fidelity for `FailureDetail` (structured subfields, Interrupted/Command codes).

use zel_proto::failure_details::{
    Category, CommandCode, FailureDetail, InterruptedCode, Throwable,
};

fn roundtrip(fd: &FailureDetail) -> FailureDetail {
    let bytes = fd.encode_to_vec();
    let back = FailureDetail::decode(&bytes).unwrap();
    assert_eq!(back.encode_to_vec(), bytes);
    back
}

#[test]
fn spawn_subfields_survive() {
    let mut fd = FailureDetail::new("boom", Category::named("spawn", "NON_ZERO_EXIT").unwrap());
    fd.spawn_catastrophic = true;
    fd.spawn_exit_code = 3;
    let back = roundtrip(&fd);
    assert_eq!(back, fd);
    assert!(back.spawn_catastrophic);
    assert_eq!(back.spawn_exit_code, 3);
}

#[test]
fn crash_subfields_survive() {
    let mut fd = FailureDetail::new("oom", Category::named("crash", "CRASH_OOM").unwrap());
    fd.crash_causes = vec![
        Throwable {
            throwable_class: "java.lang.OutOfMemoryError".into(),
            message: "heap".into(),
            stack_trace: vec!["a.b(C.java:1)".into(), "d.e(F.java:2)".into()],
        },
        Throwable {
            throwable_class: "X".into(),
            ..Throwable::default()
        },
    ];
    fd.crash_oom_cause_category = 3;
    let back = roundtrip(&fd);
    assert_eq!(back, fd);
    assert_eq!(back.exit_code(), Some(33));
}

#[test]
fn include_scanning_package_loading_code_survives() {
    let mut fd = FailureDetail::new(
        "x",
        Category::named("include_scanning", "INITIALIZE_INCLUDE_HINTS_ERROR").unwrap(),
    );
    fd.include_scanning_package_loading_code = 5;
    assert_eq!(roundtrip(&fd), fd);
}

#[test]
fn unknown_category_subfields_are_preserved() {
    // Spawn { code = 1, field 9 (unknown varint) = 7 }
    let sub = [0x08, 0x01, 0x48, 0x07];
    let mut buf = vec![0x0a, 0x01, b'm'];
    zel_proto::wire::encode_bytes_always(123, &sub, &mut buf);
    let fd = FailureDetail::decode(&buf).unwrap();
    assert_eq!(fd.encode_to_vec(), buf);
}

#[test]
fn command_codes_5_and_6_exit_36() {
    for code in [5, 6] {
        let fd = FailureDetail::new("p", Category::Command(CommandCode::from_i32(code).unwrap()));
        let back = roundtrip(&fd);
        assert_eq!(back.exit_code(), Some(36), "code {code}");
        assert_eq!(back.category, fd.category);
    }
}

#[test]
fn interrupted_codes_are_not_collapsed() {
    for code in [4, 5, 6, 7, 8, 9, 10, 17, 18, 20, 21, 22, 23, 27, 28] {
        let c = InterruptedCode::from_i32(code).unwrap();
        let fd = FailureDetail::new("i", Category::Interrupted(c));
        let back = roundtrip(&fd);
        assert_eq!(back.category.as_ref().unwrap().subcategory_code(), code);
        assert_eq!(back.exit_code(), Some(8));
    }
}
