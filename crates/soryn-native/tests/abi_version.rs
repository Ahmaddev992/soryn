use std::fs;

/// The header is the single source of truth for the kernel ABI version;
/// this keeps the Rust mirror (`KERNEL_ABI_VERSION`) honest.
#[test]
fn crate_abi_version_matches_header() {
    let header = fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../native/include/soryn/native.h"
    ))
    .expect("native/include/soryn/native.h must exist (ABI single source of truth)");
    let expected = header
        .lines()
        .find_map(|line| line.trim().strip_prefix("#define SORYN_NATIVE_ABI_VERSION"))
        .and_then(|rest| rest.trim().trim_end_matches('u').parse::<u32>().ok())
        .expect("header defines SORYN_NATIVE_ABI_VERSION");
    assert_eq!(soryn_native::KERNEL_ABI_VERSION, expected);
}
