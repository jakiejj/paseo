#ifndef PASEO_ET_NATIVE_H
#define PASEO_ET_NATIVE_H
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

typedef struct PaseoEtNativeSocket PaseoEtNativeSocket;
typedef struct PaseoEtNativeFrame PaseoEtNativeFrame;

PaseoEtNativeSocket *paseo_et_new(void);
void paseo_et_free(PaseoEtNativeSocket *socket);
int32_t paseo_et_validate_key(const uint8_t *data, size_t len);
int32_t paseo_et_connect(const PaseoEtNativeSocket *socket, const uint8_t *data, size_t len);
int32_t paseo_et_send(const PaseoEtNativeSocket *socket, const uint8_t *data, size_t len, bool binary);
int32_t paseo_et_read(const PaseoEtNativeSocket *socket, PaseoEtNativeFrame **output);
const uint8_t *paseo_et_frame_data(const PaseoEtNativeFrame *frame, size_t *length, bool *binary);
void paseo_et_frame_free(PaseoEtNativeFrame *frame);
void paseo_et_path_changed(const PaseoEtNativeSocket *socket);
void paseo_et_close(const PaseoEtNativeSocket *socket);
#endif
