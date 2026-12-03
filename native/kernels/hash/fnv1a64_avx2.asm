; fnv1a64_avx2.asm — FNV-1a 64-bit over a byte buffer.
;
; Skeletal D1 kernel: same scalar FNV-1a rounds as the Rust reference in
; crates/soryn-native/src/hash.rs, hand-written so the NASM toolchain,
; object formats, and C ABI plumbing are proven end-to-end before D2 adds
; the real SIMD lanes. Name reserves the AVX-2 slot it will occupy.
;
; uint64_t soryn_fnv1a64_avx2(const uint8_t *data, size_t len);
;
; Argument registers follow the object format's ABI: Win64 (MSVC and
; MinGW families) passes them in rcx/rdx; SysV (Linux/macOS) in rdi/rsi.

%ifidn __OUTPUT_FORMAT__, win64
    %define ARG_DATA rcx
    %define ARG_LEN  rdx
%else
    %define ARG_DATA rdi
    %define ARG_LEN  rsi
%endif

section .text

global soryn_fnv1a64_avx2

soryn_fnv1a64_avx2:
    mov     rax, 0xcbf29ce484222325     ; FNV offset basis (imm64)
    mov     r9, 0x100000001b3           ; FNV prime (imm64, load once)
    xor     r10, r10                    ; index (r10 is not an argument
    test    ARG_LEN, ARG_LEN            ; register in either ABI)
    jz      .done
.loop:
    movzx   r8d, byte [r10 + ARG_DATA]
    xor     rax, r8
    imul    rax, r9
    inc     r10
    cmp     r10, ARG_LEN
    jb      .loop
.done:
    ret
