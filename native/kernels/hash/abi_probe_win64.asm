; abi_probe_win64.asm — assembly-side ABI version probe (win64 COFF).
;
; Proves the NASM toolchain produces linkable kernel objects that carry
; the shared ABI contract. Exports the same `soryn_abi_version_probe`
; symbol as the C++ probe in abi_probe.cpp by design: a binary must
; contain exactly one definition, so a link that mixes incompatible
; object sets collides here and is refused by the linker (asserted in CI).
;
; Value mirrors SORYN_NATIVE_ABI_VERSION in ../include/soryn/native.h.

section .text

global soryn_abi_version_probe

soryn_abi_version_probe:
    mov     eax, 1                      ; SORYN_NATIVE_ABI_VERSION
    ret
