#pragma once
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

// All buffers are borrowed for one call. No pointers escape into Rust.
bool paseo_lan_verify(const uint8_t *der, size_t len, const char *name);
size_t paseo_lan_open(const uint8_t *token, size_t len, uint8_t *out, size_t capacity);
bool paseo_lan_accepted(const uint8_t *reply, size_t len);
