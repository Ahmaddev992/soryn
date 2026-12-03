; chunk_hash64_avx2.asm — chunked xxhash-style mixer, AVX-2 lanes.
;
; Bitwise contract is the scalar oracle in crates/soryn-native/src/hash.rs
; (`chunk_hash64_scalar`); every integer op here happens per independent
; 64-bit lane, so lane order is irrelevant and identity is exact.
;
; uint64_t soryn_chunk_hash64_avx2(const uint8_t *data, size_t len);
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

global soryn_chunk_hash64_avx2

soryn_chunk_hash64_avx2:
    push    rbx                         ; scratch (both ABIs preserve it)

    ; --- constants (built once; no data section needed) ---
    ; Lane seeds match the oracle exactly: [SEED, LANE1, LANE2, LANE3].
    mov     rax, 0x9E3779B97F4A7C15     ; SEED / lane 0
    vmovq   xmm0, rax
    mov     rax, 0xC2B2AE3D27D4EB4F     ; LANE1 / lane 1
    vmovq   xmm1, rax
    vpunpcklqdq xmm0, xmm0, xmm1     ; low 128: [SEED, LANE1]
    mov     rax, 0x165667B19E3779F9     ; LANE2 / lane 2
    vmovq   xmm2, rax
    mov     rax, 0x85EBCA77C2B2AE63     ; LANE3 / lane 3
    vmovq   xmm3, rax
    vpunpcklqdq xmm2, xmm2, xmm3     ; high 128: [LANE2, LANE3]
    vinserti128 ymm0, ymm0, xmm2, 1  ; lanes = [SEED, LANE1, LANE2, LANE3]
    ; PRIME_LANE broadcast (qword lanes) for vpmuludq.
    mov     rax, 0xC2B2AE3D27D4EB4F
    vmovq   xmm1, rax
    vpbroadcastq ymm1, xmm1
    ; PHI: even dword lanes must hold PRIME_LANE >> 32 for vpmuludq.
    mov     rax, 0xC2B2AE3DC2B2AE3D    ; (p_hi << 32) | p_hi
    vmovq   xmm2, rax
    vpbroadcastq ymm2, xmm2
    mov     r9, 0x165667B19E3779F9     ; PRIME_BYTE (scalar imul)
    mov     r10, 0x85EBCA77C2B2AE63    ; PRIME_MIX  (scalar imul)

    ; --- 32-byte block loop: 4 lanes in ymm0 ---
    mov     r11, ARG_LEN
    shr     r11, 5                     ; full 32-byte block count
    test    r11, r11
    jz      .no_chunks
    xor     r8d, r8d                   ; byte offset
.block:
    vmovdqu ymm3, [ARG_DATA + r8]
    vpxor   ymm3, ymm3, ymm0           ; x = lanes ^ block words
    vpsllq  ymm4, ymm3, 31
    vpsrlq  ymm5, ymm3, 33
    vpxor   ymm3, ymm4, ymm5           ; x = rotl(x, 31)
    ; lanes = x * PRIME_LANE (mod 2^64) via three 32x32 multiplies:
    vpsrlq  ymm4, ymm3, 32             ; hi parts
    vpmuludq ymm5, ymm3, ymm1          ; lo * p_lo      (exact)
    vpmuludq ymm4, ymm4, ymm1          ; hi * p_lo      (exact)
    vpmuludq ymm3, ymm3, ymm2          ; lo * p_hi      (exact)
    vpaddq  ymm4, ymm4, ymm3
    vpsllq  ymm4, ymm4, 32             ; (sum mod 2^32) << 32
    vpaddq  ymm0, ymm5, ymm4           ; new lanes
    add     r8, 32
    dec     r11
    jnz     .block
.no_chunks:
    ; acc = fold(lanes) if any block processed, else SEED.
    mov     rax, 0x9E3779B97F4A7C15    ; SEED
    cmp     ARG_LEN, 32
    jb      .seeded
    vextracti128 xmm3, ymm0, 1
    vpxor   xmm0, xmm0, xmm3
    vpextrq rax, xmm0, 0
    vpextrq r11, xmm0, 1
    xor     rax, r11
.seeded:
    ; --- remainder byte fold: acc = (acc ^ b) * PRIME_BYTE ---
    mov     rbx, ARG_LEN
    and     rbx, -32                   ; bytes already consumed
    lea     rbx, [ARG_DATA + rbx]      ; remainder pointer
    mov     r11, ARG_LEN
    and     r11, 31                    ; remainder count
    test    r11, r11
    jz      .avalanche
.rem:
    movzx   r8d, byte [rbx]
    inc     rbx
    xor     rax, r8
    imul    rax, r9
    dec     r11
    jnz     .rem
.avalanche:
    mov     r11, rax
    shr     r11, 33
    xor     rax, r11
    imul    rax, r10                   ; PRIME_MIX
    mov     r11, rax
    shr     r11, 29
    xor     rax, r11
    imul    rax, r9                    ; PRIME_BYTE
    mov     r11, rax
    shr     r11, 32
    xor     rax, r11
    pop     rbx
    vzeroupper
    ret
