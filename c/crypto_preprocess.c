/*
 * anydoc crypto preprocessing shim.
 *
 * STABLE ABI between Rust (src/preprocess.rs) and this file. Replace the
 * stub bodies below with real SDK calls (detect_simple / ctx_decrypt_mem_mt)
 * without touching the Rust side.
 *
 * Contract:
 *   detect:  0 = not encrypted (no-op path), 1 = encrypted, -1 = error
 *   decrypt: 0 = ok (*out malloc'd by C, caller frees with free(); *out_len =
 *            plaintext length == orig_size), nonzero = error code
 */

#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>

int anydoc_crypto_detect(const uint8_t *in, size_t in_len, int *encrypted) {
    (void)in;
    (void)in_len;
    /* STUB: replace with detect_simple(...) / rk_valid */
    *encrypted = 0;
    return 0;
}

/* STUB ctx lifecycle: replace with ctx_new() / ctx_set_aes_key() / ctx_free().
 * Stub ctx_new returns NULL so a stub build fails loudly if decrypt is ever
 * reached (it should not be: stub detect always reports unencrypted). */
void *anydoc_crypto_ctx_new(void) {
    return NULL;
}

int anydoc_crypto_ctx_set_key(void *ctx, const uint8_t *key, size_t key_len) {
    (void)ctx;
    (void)key;
    (void)key_len;
    return 0;
}

void anydoc_crypto_ctx_free(void *ctx) {
    (void)ctx;
}

int anydoc_crypto_decrypt_mem_mt(const uint8_t *in, size_t in_len,
                                 uint8_t **out, size_t *out_len,
                                 int n_threads) {
    (void)in;
    (void)in_len;
    (void)out;
    (void)out_len;
    (void)n_threads;
    /* STUB: replace with ctx_decrypt_mem_mt(ctx, in, in_len, out, out_len,
     * n_threads, NULL); *out_len = orig_size (plaintext), not in_len */
    return -1;
}
