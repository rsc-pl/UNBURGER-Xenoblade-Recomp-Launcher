/*
 * NXRT loader test fixture: AArch64 image carrying R_AARCH64_TLSDESC and R_AARCH64_IRELATIVE.
 * Freestanding; never executed on the host (only its layout and relocations are tested).
 * Built by make_fixture_linux.py in this folder.
 */
#define NOINL __attribute__((noinline, used))

int init_flags;

/* .init_array entry: the test registers a host function here. It checks that the IFUNC slot
 * below has already been resolved when init runs. */
NOINL void order_check(void) { init_flags |= 1; }
__attribute__((section(".init_array"), used))
void (*const init_array_entries[1])(void) = { order_check };

/* R_AARCH64_IRELATIVE: ifunc_ptr is initialised through this resolver. lld resolves the
 * IFUNC at link time; make_fixture_linux.py rewrites the resulting RELATIVE relocation
 * into IRELATIVE (the shape a preemptible SDK module carries). */
NOINL void* ifunc_resolver(void) { return (void*)order_check; }
NOINL int ifunc_data(void) __attribute__((ifunc("ifunc_resolver")));
int (*ifunc_ptr)(void) = ifunc_data;

/* R_AARCH64_TLSDESC: global-dynamic TLS access goes through a 16-byte descriptor. */
__thread int tls_desc_a __attribute__((tls_model("global-dynamic"))) = 42;
__thread int tls_desc_b[4] __attribute__((tls_model("global-dynamic"))) = { 5, 6, 7, 8 };
NOINL int get_tls_desc(void) { return tls_desc_a + tls_desc_b[0]; }
