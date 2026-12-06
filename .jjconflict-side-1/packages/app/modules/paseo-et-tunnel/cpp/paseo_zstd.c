#include "paseo_zstd.h"

#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "zstd/zstd.h"

// Caps one call's output so a hostile peer cannot inflate a small payload without bound.
#define PASEO_ZSTD_MAX_OUTPUT ((size_t)256 * 1024 * 1024)
// Matches the daemon's window, which uses the zstd default levels (<= 8 MiB windows).
#define PASEO_ZSTD_WINDOW_LOG_MAX 27

struct paseo_zstd_decoder {
  ZSTD_DCtx *dctx;
};

paseo_zstd_decoder *paseo_zstd_create(void) {
  paseo_zstd_decoder *decoder = calloc(1, sizeof(*decoder));
  if (decoder == NULL) return NULL;
  decoder->dctx = ZSTD_createDCtx();
  if (decoder->dctx == NULL) {
    free(decoder);
    return NULL;
  }
  ZSTD_DCtx_setParameter(decoder->dctx, ZSTD_d_windowLogMax, PASEO_ZSTD_WINDOW_LOG_MAX);
  return decoder;
}

void paseo_zstd_free(paseo_zstd_decoder *decoder) {
  if (decoder == NULL) return;
  ZSTD_freeDCtx(decoder->dctx);
  free(decoder);
}

static int fail(char *error, size_t error_len, const char *message) {
  if (error != NULL && error_len > 0) snprintf(error, error_len, "%s", message);
  return 1;
}

int paseo_zstd_decompress(paseo_zstd_decoder *decoder, const uint8_t *input, size_t input_len,
                          uint8_t **output, size_t *output_len, char *error, size_t error_len) {
  *output = NULL;
  *output_len = 0;
  if (decoder == NULL) return fail(error, error_len, "zstd decoder is closed");

  size_t capacity = input_len * 4;
  if (capacity < ZSTD_DStreamOutSize()) capacity = ZSTD_DStreamOutSize();
  uint8_t *buffer = malloc(capacity);
  if (buffer == NULL) return fail(error, error_len, "out of memory");

  ZSTD_inBuffer in = {input, input_len, 0};
  size_t produced = 0;
  for (;;) {
    if (produced == capacity) {
      if (capacity >= PASEO_ZSTD_MAX_OUTPUT) {
        free(buffer);
        return fail(error, error_len, "zstd output exceeds the per-message limit");
      }
      size_t next = capacity * 2;
      if (next > PASEO_ZSTD_MAX_OUTPUT) next = PASEO_ZSTD_MAX_OUTPUT;
      uint8_t *grown = realloc(buffer, next);
      if (grown == NULL) {
        free(buffer);
        return fail(error, error_len, "out of memory");
      }
      buffer = grown;
      capacity = next;
    }
    ZSTD_outBuffer out = {buffer + produced, capacity - produced, 0};
    size_t status = ZSTD_decompressStream(decoder->dctx, &out, &in);
    produced += out.pos;
    if (ZSTD_isError(status)) {
      free(buffer);
      return fail(error, error_len, ZSTD_getErrorName(status));
    }
    // Done once every input byte is consumed and the decoder had spare output room,
    // which means it has flushed everything it can from the data so far.
    if (in.pos == in.size && out.pos < out.size) break;
  }

  if (produced == 0) {
    free(buffer);
    return 0;
  }
  *output = buffer;
  *output_len = produced;
  return 0;
}
