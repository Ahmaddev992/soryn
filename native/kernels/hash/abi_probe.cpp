// ABI-version probe compiled per ABI family (MSVC and MinGW/GNU).
//
// Each family produces an object exporting `soryn_abi_version_probe` from
// the shared header. Linking one object from each family into a single
// binary is exactly the mistake stage 1 must never ship — the duplicate
// symbol makes the linker refuse the mix, which the CI workflow asserts.
#include "soryn/native.h"

extern "C" unsigned soryn_abi_version_probe(void) {
    return SORYN_NATIVE_ABI_VERSION;
}
