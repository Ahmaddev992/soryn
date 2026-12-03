; scan_tokens_avx2.asm — whitespace-delimited token-start scan, AVX-2.
;
; Bitwise contract is the scalar oracle in crates/soryn-native/src/text.rs
; (`scan_tokens_scalar`): a token is a maximal run of non-delimiter bytes
; (delimiters: 0x20 and 0x09–0x0D); the kernel emits the offset of every
; token start, capped at `cap` stores, and returns the number written.
;
; size_t soryn_scan_tokens_avx2(const uint8_t *data, size_t len,
;                               uint32_t *out, size_t cap);
;
; Argument registers follow the object format's ABI: Win64 (MSVC and
; MinGW families) passes them in rcx/rdx/r8/r9; SysV in rdi/rsi/rdx/rcx.
; Internally both paths map to: data=ARG_DATA, len=r11, out=rdx, cap=rbp.

%ifidn __OUTPUT_FORMAT__, win64
    %define ARG_DATA rcx
%else
    %define ARG_DATA rdi
%endif

section .text

global soryn_scan_tokens_avx2

soryn_scan_tokens_avx2:
    push    rbx
    push    rbp
%ifidn __OUTPUT_FORMAT__, win64
    mov     r11, rdx                    ; len
    mov     rdx, r8                     ; out
    mov     rbp, r9                     ; cap
%else
    mov     r11, rsi                    ; len
    mov     rbp, rcx                    ; cap
%endif
    xor     r8d, r8d                    ; count (offsets written)
    mov     r9d, 1                      ; carry: virtual delimiter before the buffer
    xor     r10d, r10d                  ; byte offset of the block cursor

    ; --- byte constants (built once; no data section) ---
    vpxor   xmm1, xmm1
    vpbroadcastb ymm1, xmm1            ; splat(0)
    mov     eax, 8
    vmovd   xmm3, eax
    vpbroadcastb ymm3, xmm3            ; splat(8)
    mov     eax, 5
    vmovd   xmm4, eax
    vpbroadcastb ymm4, xmm4            ; splat(5)
    mov     eax, 32
    vmovd   xmm5, eax
    vpbroadcastb ymm5, xmm5            ; splat(0x20)

.block:
    cmp     r11, 32
    jb      .tail
    vmovdqu ymm0, [ARG_DATA + r10]
    ; delim(x) = (x == 32) | (9 <= x <= 13), via saturating arithmetic:
    ;   g = max(0, x-8); in-range = (g != 0) & (g <= 5)
    vpsubusb ymm6, ymm0, ymm3          ; g
    vpsubusb ymm2, ymm6, ymm4          ; g - 5 (saturating)
    vpcmpeqb ymm2, ymm2, ymm1          ; g <= 5
    vpcmpeqb ymm7, ymm6, ymm1          ; g == 0
    vpandn   ymm2, ymm7, ymm2          ; in [9, 13]
    vpcmpeqb ymm7, ymm0, ymm5          ; x == 32
    vpor     ymm2, ymm2, ymm7          ; delim mask bytes
    vpmovmskb ebx, ymm2               ; m
    ; starts = ~m & ((m << 1) | carry)
    mov     eax, ebx
    shl     eax, 1
    or      eax, r9d                   ; old carry feeds bit 0
    mov     r9d, ebx
    shr     r9d, 31                    ; new carry = m bit 31
    andn    eax, ebx, eax              ; ~m & (...)   (BMI1)
    add     r10, 32
    sub     r11, 32
.emit:
    test    eax, eax
    jz      .block
    tzcnt   ebx, eax                   ; bit index within the block (BMI1)
    cmp     r8, rbp                    ; count == cap → stop storing
    jae     .done
    lea     ebx, [rbx + r10 - 32]      ; absolute offset of the token start
    mov     [rdx + r8*4], ebx
    inc     r8
    blsr    eax, eax                   ; clear lowest set bit (BMI1)
    jmp     .emit

.tail:
    ; Byte-wise tail with the same start rule; in_token = (carry == 0).
    xor     eax, eax
    test    r9d, r9d
    setz    al                         ; in_token flag
.tloop:
    test    r11, r11
    jz      .done
    movzx   r9d, byte [ARG_DATA + r10]
    lea     ebx, [r9 - 9]
    cmp     ebx, 4
    jbe     .tdelim
    cmp     r9d, 32
    je      .tdelim
    test    eax, eax                   ; in token: no emission
    jnz     .tnext
    cmp     r8, rbp
    jae     .done
    mov     [rdx + r8*4], r10d
    inc     r8
    mov     eax, 1                     ; entering a token
    jmp     .tnext
.tdelim:
    xor     eax, eax
.tnext:
    inc     r10
    dec     r11
    jmp     .tloop

.done:
    mov     rax, r8
    pop     rbp
    pop     rbx
    vzeroupper
    ret
