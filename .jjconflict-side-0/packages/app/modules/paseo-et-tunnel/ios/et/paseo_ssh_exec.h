// Runs one command over SSH with a pinned host key. Linked only when the ET SDK is
// vendored: it calls libssh2, which the SDK's CETTunnel static library contains.
#ifndef PASEO_SSH_EXEC_H
#define PASEO_SSH_EXEC_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

enum {
  PASEO_SSH_OK = 0,
  PASEO_SSH_INVALID = 1,
  PASEO_SSH_CONNECT = 2,
  PASEO_SSH_TIMEOUT = 3,
  PASEO_SSH_HOST_KEY_MISMATCH = 4,
  PASEO_SSH_AUTH = 5,
  PASEO_SSH_IO = 6,
  PASEO_SSH_LIMIT = 7,
};

/// On PASEO_SSH_OK, `*output` is a malloc'd copy of stdout (free with free()) and
/// `*exit_status` holds the remote exit status. `error` receives a message on failure.
int paseo_ssh_exec(const char *host, uint16_t port, const char *user, const char *private_key,
                   const char *passphrase, const uint8_t *host_key, size_t host_key_len,
                   const char *command, uint32_t timeout_ms, int *exit_status, char **output,
                   size_t *output_len, char *error, size_t error_len);

#ifdef __cplusplus
}
#endif

#endif
