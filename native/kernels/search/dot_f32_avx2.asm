; dot_f32_avx2.asm — f32 dot product with a fixed summation contract.
;
; Bitwise contract is the scalar oracle in crates/soryn-native/src/search.rs
; (`dot_f32_scalar`): two 8-lane accumulators over 16 elements per step,
; tail elements folded sequentially into lane 0 of accumulator A, then two
; vaddps+vpermilps fold passes per accumulator and a final `fold(A) +
; fold(B)`. No FMA — multiply and add round separately, exactly like the
; Rust oracle. Contract scope: finite inputs; NaN payload selection is not
; part of the contract (see the oracle's module docs).
;
; float soryn_dot_f32_avx2(const float *a, const float *b, size_t n);
; Precondition: n <= min(len(a), len(b)) — the Rust wrapper asserts
; equal lengths before dispatch.
;
; Argument registers follow the object format's ABI: Win64 (MSVC and
; MinGW families) passes them in rcx/rdx/r8; SysV in rdi/rsi/rdx.
; Result returns in xmm0 for both ABIs.

%ifidn __OUTPUT_FORMAT__, win64
    %define ARG_A rcx
    %define ARG_B rdx
    %define ARG_N r8
%else
    %define ARG_A rdi
    %define ARG_B rsi
    %define ARG_N rdx
%endif

section .text

global soryn_dot_f32_avx2

soryn_dot_f32_avx2:
    vxorps  ymm4, ymm4, ymm4            ; accumulator A (8 f32 lanes)
    vxorps  ymm5, ymm5, ymm5            ; accumulator B
    xor     r10d, r10d                  ; element index
    mov     r11, ARG_N
    and     r11, -16                    ; elements fed as 16-element steps
.loop:
    cmp     r10, r11
    jae     .tail
    vmovups ymm0, [ARG_A + r10*4]
    vmovups ymm1, [ARG_B + r10*4]
    vmovups ymm2, [ARG_A + r10*4 + 32]
    vmovups ymm3, [ARG_B + r10*4 + 32]
    vmulps  ymm0, ymm0, ymm1
    vmulps  ymm2, ymm2, ymm3
    vaddps  ymm4, ymm4, ymm0            ; lane j: acc_a[j] += a*b
    vaddps  ymm5, ymm5, ymm2            ; lane j: acc_b[j] += a*b
    add     r10, 16
    jmp     .loop
.tail:
    cmp     r10, ARG_N
    jae     .fold
    ; VEX-128 scalar ops ZERO the destination's upper 128 bits, so a
    ; vaddss straight into xmm4 would wipe acc_a lanes 4-7. Accumulate
    ; in scratch xmm6 (seeded with acc_a's low 128) and splice back.
    vmovups xmm6, xmm4                    ; [acc_a0..acc_a3]
.tail_loop:
    vmovss  xmm0, dword [ARG_A + r10*4]
    vmulss  xmm0, xmm0, dword [ARG_B + r10*4]
    vaddss  xmm6, xmm6, xmm0              ; acc_a[0] += a[k] * b[k]
    inc     r10
    cmp     r10, ARG_N
    jb      .tail_loop
    vinsertf128 ymm4, ymm4, xmm6, 0       ; lane0 updated, upper intact
.fold:
    ; fold(acc) mirrors fold8() in the Rust oracle exactly: per 128-bit
    ; half, v1 = f1+f0, v2 = f3+f2, v3 = v2+v1; result = v3 + v6 where
    ; v6 = (f7+f6)+(f5+f4). Shuffles + VADDPS (not VHADDPS) because
    ; HADDPS propagates NaN payloads differently from the standard
    ; add-NaN rule the scalar vaddss path follows — VADDPS keeps the
    ; kernel bit-identical to the oracle even on NaN/Inf inputs.
    vpermilps ymm0, ymm4, 0xdd          ; SRC1: [f1, f3, f1, f3 | f5, f7, f5, f7]
    vpermilps ymm2, ymm4, 0x88          ; SRC2: [f0, f2, f0, f2 | f4, f6, f4, f6]
    vaddps    ymm0, ymm0, ymm2          ; [v1, v2, v1, v2 | v4, v5, v4, v5]
    vpermilps ymm2, ymm0, 0x55          ; SRC1: v2 x4 | v5 x4
    vpermilps ymm3, ymm0, 0x00          ; SRC2: v1 x4 | v4 x4
    vaddps    ymm0, ymm2, ymm3          ; [v3, ... | v6, ...]
    vpermilps ymm1, ymm5, 0xdd
    vpermilps ymm2, ymm5, 0x88
    vaddps    ymm1, ymm1, ymm2
    vpermilps ymm2, ymm1, 0x55
    vpermilps ymm3, ymm1, 0x00
    vaddps    ymm1, ymm2, ymm3
    vextractf128 xmm2, ymm0, 1          ; v6 of A
    vaddss    xmm0, xmm0, xmm2          ; xmm0 = fold(A) = v3 + v6
    vextractf128 xmm3, ymm1, 1          ; v6 of B
    vaddss    xmm1, xmm1, xmm3          ; xmm1 = fold(B)
    vaddss    xmm0, xmm0, xmm1          ; fold(A) + fold(B)
    vzeroupper
    ret
