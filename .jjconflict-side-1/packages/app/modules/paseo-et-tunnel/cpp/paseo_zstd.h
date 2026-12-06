// Streaming zstd decoder shared by the iOS and Android modules.
// One decoder per WebSocket channel. Frames may end and restart on the same decoder.
#ifndef PASEO_ZSTD_H
#define PASEO_ZSTD_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct paseo_zstd_decoder paseo_zstd_decoder;

/// Returns NULL when allocation fails.
paseo_zstd_decoder *paseo_zstd_create(void);
void paseo_zstd_free(paseo_zstd_decoder *decoder);

/// Decodes all of `input`. On success returns 0 and sets `*output` to a malloc'd
/// buffer of `*output_len` bytes (NULL when empty) that the caller frees with free().
/// On failure returns a non-zero code and fills `error` (may be NULL) with a message.
int paseo_zstd_decompress(paseo_zstd_decoder *decoder, const uint8_t *input, size_t input_len,
                          uint8_t **output, size_t *output_len, char *error, size_t error_len);

#ifdef __cplusplus
}
#endif

#endif
