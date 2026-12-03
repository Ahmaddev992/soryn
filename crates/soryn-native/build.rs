//! Build script for `soryn-native`.
//!
//! NASM assembly is compiled by invoking `nasm` directly — never the `cc`
//! crate's asm path, which does not expose the object-format control the
//! MSVC/MinGW split needs. The default build is offline-safe: nothing here
//! shells out unless the `simd-nasm` feature is enabled.

use std::path::PathBuf;

fn main() {
    use std::env;

    println!("cargo:rerun-if-changed=build.rs");

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR set by cargo"));

    #[cfg(feature = "simd-nasm")]
    compile_nasm_kernels(&out_dir);

    #[cfg(not(feature = "simd-nasm"))]
    let _ = &out_dir;
}

/// Compile each NASM kernel for the target's object format.
///
/// Format follows the ABI family split:
/// - `windows-msvc` / `windows-gnu` → Win64 COFF (`-f win64`)
/// - `apple` → Mach-O64
/// - everything else → ELF64
///
/// (source path under `native/kernels/`, object name) — one entry per
/// exported kernel. Objects are handed to the linker directly via
/// `rustc-link-arg*` so no archive step is needed and every object
/// format (ELF64 / Win64 COFF / Mach-O64) links unchanged.
#[cfg(feature = "simd-nasm")]
fn compile_nasm_kernels(out_dir: &std::path::Path) {
    use std::env;
    use std::process::Command;

    const KERNELS: &[(&str, &str)] = &[
        ("hash/fnv1a64_avx2.asm", "fnv1a64_avx2"),
        ("hash/chunk_hash64_avx2.asm", "chunk_hash64_avx2"),
        ("text/scan_tokens_avx2.asm", "scan_tokens_avx2"),
        ("search/dot_f32_avx2.asm", "dot_f32_avx2"),
    ];

    let env_target = env::var("TARGET").expect("TARGET set by cargo");
    let target: &str = &env_target;
    let (format, ext) = if target.contains("windows") {
        ("win64", "obj")
    } else if target.contains("apple") {
        ("macho64", "o")
    } else {
        ("elf64", "o")
    };

    println!("cargo:rerun-if-changed=../../native/kernels");
    println!("cargo:rerun-if-changed=../../native/include");

    for (src, name) in KERNELS {
        let src = PathBuf::from("../../native/kernels").join(src);
        let obj = out_dir.join(format!("{name}.{ext}"));
        let status = Command::new("nasm")
            .arg("-f")
            .arg(format)
            .arg("-I")
            .arg("../../native/include/")
            .arg(&src)
            .arg("-o")
            .arg(&obj)
            .status()
            .unwrap_or_else(|e| {
                panic!("nasm not found (feature simd-nasm requires NASM on PATH): {e}")
            });
        if !status.success() {
            panic!("nasm failed for {name}");
        }
        // Link the object into every target that pulls in soryn-native —
        // `rustc-link-arg` covers bins, benches, cdylibs AND test binaries
        // (the differential harness links the raw exports); emitting the
        // `-tests` variant as well would duplicate each object.
        //
        // No `canonicalize()`: on Windows it yields a `\\?\` verbatim
        // UNC path that GNU ld rejects. OUT_DIR is already absolute;
        // forward slashes are accepted by both MSVC and GNU ld.
        println!(
            "cargo:rustc-link-arg={}",
            obj.display().to_string().replace('\\', "/")
        );
    }
}
