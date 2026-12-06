// JNI entry points for sh.paseo.ettunnel.ZstdNative.
#include <jni.h>
#include <stdint.h>
#include <stdlib.h>

#include "paseo_zstd.h"

static void throw_zstd(JNIEnv *env, const char *message) {
  jclass error = (*env)->FindClass(env, "java/lang/IllegalStateException");
  if (error != NULL) (*env)->ThrowNew(env, error, message);
}

JNIEXPORT jlong JNICALL Java_sh_paseo_ettunnel_ZstdNative_create(JNIEnv *env, jclass clazz) {
  (void)env;
  (void)clazz;
  return (jlong)(intptr_t)paseo_zstd_create();
}

JNIEXPORT void JNICALL Java_sh_paseo_ettunnel_ZstdNative_free(JNIEnv *env, jclass clazz,
                                                             jlong handle) {
  (void)env;
  (void)clazz;
  paseo_zstd_free((paseo_zstd_decoder *)(intptr_t)handle);
}

JNIEXPORT jbyteArray JNICALL Java_sh_paseo_ettunnel_ZstdNative_decompress(JNIEnv *env,
                                                                         jclass clazz,
                                                                         jlong handle,
                                                                         jbyteArray input) {
  (void)clazz;
  jsize length = (*env)->GetArrayLength(env, input);
  jbyte *bytes = (*env)->GetByteArrayElements(env, input, NULL);
  if (bytes == NULL) return NULL;
  uint8_t *output = NULL;
  size_t output_len = 0;
  char message[160];
  int status = paseo_zstd_decompress((paseo_zstd_decoder *)(intptr_t)handle,
                                     (const uint8_t *)bytes, (size_t)length, &output,
                                     &output_len, message, sizeof(message));
  (*env)->ReleaseByteArrayElements(env, input, bytes, JNI_ABORT);
  if (status != 0) {
    throw_zstd(env, message);
    return NULL;
  }
  jbyteArray result = (*env)->NewByteArray(env, (jsize)output_len);
  if (result != NULL && output_len > 0) {
    (*env)->SetByteArrayRegion(env, result, 0, (jsize)output_len, (const jbyte *)output);
  }
  free(output);
  return result;
}
