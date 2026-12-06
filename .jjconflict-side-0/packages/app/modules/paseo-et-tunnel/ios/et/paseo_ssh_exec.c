#include "paseo_ssh_exec.h"

#include <errno.h>
#include <fcntl.h>
#include <netdb.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <poll.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/types.h>
#include <time.h>
#include <unistd.h>

// libssh2 1.11 as bundled by libssh2-sys 0.3.4 inside CETTunnel.xcframework. Declared
// here instead of vendoring libssh2.h; keep in sync with that header.
typedef struct _LIBSSH2_SESSION LIBSSH2_SESSION;
typedef struct _LIBSSH2_CHANNEL LIBSSH2_CHANNEL;
extern int libssh2_init(int flags);
extern LIBSSH2_SESSION *libssh2_session_init_ex(void *(*alloc)(size_t, void **),
                                                void (*dealloc)(void *, void **),
                                                void *(*realloc)(void *, size_t, void **),
                                                void *abstract);
extern void libssh2_session_set_blocking(LIBSSH2_SESSION *session, int blocking);
extern void libssh2_session_set_timeout(LIBSSH2_SESSION *session, long timeout_ms);
extern int libssh2_session_handshake(LIBSSH2_SESSION *session, int sock);
extern const char *libssh2_session_hostkey(LIBSSH2_SESSION *session, size_t *len, int *type);
extern int libssh2_userauth_publickey_frommemory(LIBSSH2_SESSION *session, const char *username,
                                                 size_t username_len, const char *publickeyfiledata,
                                                 size_t publickeyfiledata_len,
                                                 const char *privatekeyfiledata,
                                                 size_t privatekeyfiledata_len,
                                                 const char *passphrase);
extern LIBSSH2_CHANNEL *libssh2_channel_open_ex(LIBSSH2_SESSION *session, const char *channel_type,
                                                unsigned int channel_type_len,
                                                unsigned int window_size, unsigned int packet_size,
                                                const char *message, unsigned int message_len);
extern int libssh2_channel_process_startup(LIBSSH2_CHANNEL *channel, const char *request,
                                           unsigned int request_len, const char *message,
                                           unsigned int message_len);
extern long libssh2_channel_read_ex(LIBSSH2_CHANNEL *channel, int stream_id, char *buf,
                                    size_t buflen);
extern int libssh2_channel_send_eof(LIBSSH2_CHANNEL *channel);
extern int libssh2_channel_close(LIBSSH2_CHANNEL *channel);
extern int libssh2_channel_wait_closed(LIBSSH2_CHANNEL *channel);
extern int libssh2_channel_get_exit_status(LIBSSH2_CHANNEL *channel);
extern int libssh2_channel_free(LIBSSH2_CHANNEL *channel);
extern int libssh2_session_disconnect_ex(LIBSSH2_SESSION *session, int reason,
                                         const char *description, const char *lang);
extern int libssh2_session_free(LIBSSH2_SESSION *session);
extern int libssh2_session_last_error(LIBSSH2_SESSION *session, char **errmsg, int *errmsg_len,
                                      int want_buf);

#define PASEO_LIBSSH2_ERROR_TIMEOUT (-9)
#define PASEO_LIBSSH2_ERROR_SOCKET_TIMEOUT (-30)
#define PASEO_LIBSSH2_WINDOW_DEFAULT (2 * 1024 * 1024)
#define PASEO_LIBSSH2_PACKET_DEFAULT 32768
#define PASEO_SSH_DISCONNECT_BY_APPLICATION 11
#define PASEO_SSH_MAX_OUTPUT (1024 * 1024)

static pthread_once_t init_once = PTHREAD_ONCE_INIT;
static int init_status = -1;
static void init_libssh2(void) { init_status = libssh2_init(0); }

static int64_t now_ms(void) {
  struct timespec ts;
  clock_gettime(CLOCK_MONOTONIC, &ts);
  return (int64_t)ts.tv_sec * 1000 + ts.tv_nsec / 1000000;
}

static int fail(char *error, size_t error_len, int code, const char *format, const char *detail) {
  if (error != NULL && error_len > 0) snprintf(error, error_len, format, detail ? detail : "");
  return code;
}

static int session_fail(LIBSSH2_SESSION *session, int rc, char *error, size_t error_len, int code,
                        const char *what) {
  char *message = NULL;
  libssh2_session_last_error(session, &message, NULL, 0);
  if (error != NULL && error_len > 0) {
    snprintf(error, error_len, "%s: %s", what, message ? message : "unknown error");
  }
  if (rc == PASEO_LIBSSH2_ERROR_TIMEOUT || rc == PASEO_LIBSSH2_ERROR_SOCKET_TIMEOUT) {
    return PASEO_SSH_TIMEOUT;
  }
  return code;
}

// Arms libssh2's per-call timeout with whatever is left of the overall budget.
static int arm(LIBSSH2_SESSION *session, int64_t deadline) {
  int64_t left = deadline - now_ms();
  if (left <= 0) return 0;
  libssh2_session_set_timeout(session, (long)left);
  return 1;
}

static int dial(const char *host, uint16_t port, int64_t deadline, char *error, size_t error_len,
                int *out_fd) {
  struct addrinfo hints;
  memset(&hints, 0, sizeof(hints));
  hints.ai_family = AF_UNSPEC;
  hints.ai_socktype = SOCK_STREAM;
  hints.ai_protocol = IPPROTO_TCP;
  char service[8];
  snprintf(service, sizeof(service), "%u", (unsigned)port);
  struct addrinfo *list = NULL;
  int status = getaddrinfo(host, service, &hints, &list);
  if (status != 0 || list == NULL) {
    return fail(error, error_len, PASEO_SSH_CONNECT, "Could not resolve host: %s",
                gai_strerror(status));
  }
  int result = PASEO_SSH_CONNECT;
  fail(error, error_len, PASEO_SSH_CONNECT, "Could not connect to the SSH port%s", "");
  for (struct addrinfo *info = list; info != NULL; info = info->ai_next) {
    int64_t left = deadline - now_ms();
    if (left <= 0) {
      result = fail(error, error_len, PASEO_SSH_TIMEOUT, "Timed out connecting to SSH%s", "");
      break;
    }
    int fd = socket(info->ai_family, info->ai_socktype, info->ai_protocol);
    if (fd < 0) continue;
    int on = 1;
#ifdef SO_NOSIGPIPE
    setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &on, sizeof(on));
#endif
    setsockopt(fd, IPPROTO_TCP, TCP_NODELAY, &on, sizeof(on));
    int flags = fcntl(fd, F_GETFL, 0);
    fcntl(fd, F_SETFL, flags | O_NONBLOCK);
    int rc = connect(fd, info->ai_addr, info->ai_addrlen);
    if (rc != 0 && errno == EINPROGRESS) {
      struct pollfd pfd = {fd, POLLOUT, 0};
      int ready = poll(&pfd, 1, (int)left);
      if (ready > 0) {
        int socket_error = 0;
        socklen_t length = sizeof(socket_error);
        getsockopt(fd, SOL_SOCKET, SO_ERROR, &socket_error, &length);
        rc = socket_error == 0 ? 0 : -1;
        if (socket_error != 0) {
          fail(error, error_len, PASEO_SSH_CONNECT, "SSH connect failed: %s",
               strerror(socket_error));
        }
      } else {
        rc = -1;
        if (ready == 0) {
          result = fail(error, error_len, PASEO_SSH_TIMEOUT, "Timed out connecting to SSH%s", "");
        }
      }
    } else if (rc != 0) {
      fail(error, error_len, PASEO_SSH_CONNECT, "SSH connect failed: %s", strerror(errno));
    }
    if (rc == 0) {
      fcntl(fd, F_SETFL, flags & ~O_NONBLOCK);
      *out_fd = fd;
      freeaddrinfo(list);
      return PASEO_SSH_OK;
    }
    close(fd);
  }
  freeaddrinfo(list);
  return result;
}

int paseo_ssh_exec(const char *host, uint16_t port, const char *user, const char *private_key,
                   const char *passphrase, const uint8_t *host_key, size_t host_key_len,
                   const char *command, uint32_t timeout_ms, int *exit_status, char **output,
                   size_t *output_len, char *error, size_t error_len) {
  *output = NULL;
  *output_len = 0;
  *exit_status = -1;
  if (host == NULL || *host == '\0' || port == 0 || user == NULL || *user == '\0' ||
      private_key == NULL || host_key == NULL || host_key_len == 0 || command == NULL ||
      timeout_ms == 0) {
    return fail(error, error_len, PASEO_SSH_INVALID, "Invalid SSH exec arguments%s", "");
  }
  pthread_once(&init_once, init_libssh2);
  if (init_status != 0) return fail(error, error_len, PASEO_SSH_IO, "libssh2 init failed%s", "");

  int64_t deadline = now_ms() + timeout_ms;
  int fd = -1;
  int code = dial(host, port, deadline, error, error_len, &fd);
  if (code != PASEO_SSH_OK) return code;

  LIBSSH2_SESSION *session = libssh2_session_init_ex(NULL, NULL, NULL, NULL);
  if (session == NULL) {
    close(fd);
    return fail(error, error_len, PASEO_SSH_IO, "libssh2 session allocation failed%s", "");
  }
  libssh2_session_set_blocking(session, 1);
  LIBSSH2_CHANNEL *channel = NULL;
  char *buffer = NULL;
  size_t used = 0;
  int rc;

  if (!arm(session, deadline)) {
    code = fail(error, error_len, PASEO_SSH_TIMEOUT, "SSH timed out%s", "");
    goto done;
  }
  rc = libssh2_session_handshake(session, fd);
  if (rc != 0) {
    code = session_fail(session, rc, error, error_len, PASEO_SSH_CONNECT, "SSH handshake failed");
    goto done;
  }

  // Compare the raw wire blob before sending any credential.
  size_t actual_len = 0;
  int key_type = 0;
  const char *actual = libssh2_session_hostkey(session, &actual_len, &key_type);
  if (actual == NULL || actual_len != host_key_len || memcmp(actual, host_key, host_key_len) != 0) {
    code = fail(error, error_len, PASEO_SSH_HOST_KEY_MISMATCH,
                "The SSH host key does not match the pinned key%s", "");
    goto done;
  }

  if (!arm(session, deadline)) {
    code = fail(error, error_len, PASEO_SSH_TIMEOUT, "SSH timed out%s", "");
    goto done;
  }
  rc = libssh2_userauth_publickey_frommemory(session, user, strlen(user), NULL, 0, private_key,
                                             strlen(private_key), passphrase);
  if (rc != 0) {
    code = session_fail(session, rc, error, error_len, PASEO_SSH_AUTH, "SSH authentication failed");
    goto done;
  }

  if (!arm(session, deadline)) {
    code = fail(error, error_len, PASEO_SSH_TIMEOUT, "SSH timed out%s", "");
    goto done;
  }
  channel = libssh2_channel_open_ex(session, "session", 7, PASEO_LIBSSH2_WINDOW_DEFAULT,
                                    PASEO_LIBSSH2_PACKET_DEFAULT, NULL, 0);
  if (channel == NULL) {
    code = session_fail(session, 0, error, error_len, PASEO_SSH_IO, "SSH channel open failed");
    goto done;
  }
  rc = libssh2_channel_process_startup(channel, "exec", 4, command, (unsigned int)strlen(command));
  if (rc != 0) {
    code = session_fail(session, rc, error, error_len, PASEO_SSH_IO, "SSH exec failed");
    goto done;
  }
  libssh2_channel_send_eof(channel);

  size_t capacity = 4096;
  buffer = malloc(capacity);
  if (buffer == NULL) {
    code = fail(error, error_len, PASEO_SSH_IO, "out of memory%s", "");
    goto done;
  }
  for (;;) {
    if (!arm(session, deadline)) {
      code = fail(error, error_len, PASEO_SSH_TIMEOUT, "SSH timed out%s", "");
      goto done;
    }
    if (used == capacity) {
      if (capacity >= PASEO_SSH_MAX_OUTPUT) {
        code = fail(error, error_len, PASEO_SSH_LIMIT, "SSH command output is too large%s", "");
        goto done;
      }
      char *grown = realloc(buffer, capacity * 2);
      if (grown == NULL) {
        code = fail(error, error_len, PASEO_SSH_IO, "out of memory%s", "");
        goto done;
      }
      buffer = grown;
      capacity *= 2;
    }
    long n = libssh2_channel_read_ex(channel, 0, buffer + used, capacity - used);
    if (n == 0) break;
    if (n < 0) {
      code = session_fail(session, (int)n, error, error_len, PASEO_SSH_IO, "SSH read failed");
      goto done;
    }
    used += (size_t)n;
  }
  // Drain stderr so the close handshake is not held up by unread data.
  for (;;) {
    char discard[1024];
    if (!arm(session, deadline)) break;
    long n = libssh2_channel_read_ex(channel, 1, discard, sizeof(discard));
    if (n <= 0) break;
  }
  if (arm(session, deadline)) {
    libssh2_channel_close(channel);
    libssh2_channel_wait_closed(channel);
  }
  *exit_status = libssh2_channel_get_exit_status(channel);
  *output = buffer;
  *output_len = used;
  buffer = NULL;
  code = PASEO_SSH_OK;

done:
  free(buffer);
  if (channel != NULL) libssh2_channel_free(channel);
  libssh2_session_disconnect_ex(session, PASEO_SSH_DISCONNECT_BY_APPLICATION, "done", "");
  libssh2_session_free(session);
  close(fd);
  return code;
}
