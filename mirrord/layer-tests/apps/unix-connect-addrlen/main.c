// Calls `connect(2)` on a Unix socket with the same `sun_path` but different
// `addrlen` values: the exact length, a padded `sockaddr_un`, and PHP's
// `offsetof(sockaddr_un, sun_path) + strlen(path)` form that omits the NUL,
// and libuv >= 1.53's zero-padded 255-byte buffer, larger than `sockaddr_storage`.
// The layer is expected to send the same complete pathname to the agent.
//
// Before that, calls `bind(2)` and `connect(2)` with a null address, which must fail with the same
// error as without mirrord: `EFAULT` on Linux, `EDESTADDRREQ` and `EINVAL` on macOS.

#include <errno.h>
#include <stddef.h>
#include <stdio.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>

#ifdef __APPLE__
#define BIND_NULL_ERRNO EDESTADDRREQ
#define CONNECT_NULL_ERRNO EINVAL
#else
#define BIND_NULL_ERRNO EFAULT
#define CONNECT_NULL_ERRNO EFAULT
#endif

static const char SOCKET_PATH[] = "/tmp/mirrord_test_uds_addrlen.sock";

static void try_connect(socklen_t addrlen, const char *label) {
    int fd = socket(AF_UNIX, SOCK_STREAM, 0);
    if (fd < 0) {
        perror("socket");
        return;
    }

    // Backed by a 255-byte buffer so every `addrlen` below is readable.
    union {
        struct sockaddr_un un;
        char buf[255];
    } addr;
    memset(&addr, 0, sizeof(addr));
    addr.un.sun_family = AF_UNIX;
    strncpy(addr.un.sun_path, SOCKET_PATH, sizeof(addr.un.sun_path) - 1);

    int ret = connect(fd, (const struct sockaddr *)&addr, addrlen);
    printf("[%s] connect ret=%d\n", label, ret);

    close(fd);
}

static int null_address_fails(int (*call)(int, const struct sockaddr *, socklen_t),
                              int expected_errno, const char *label) {
    int fd = socket(AF_UNIX, SOCK_STREAM, 0);
    if (fd < 0) {
        perror("socket");
        return 0;
    }

    int ret = call(fd, NULL, sizeof(struct sockaddr_un));
    int err = errno;
    printf("[%s] null address ret=%d errno=%d\n", label, ret, err);

    close(fd);
    return ret == -1 && err == expected_errno;
}

int main(void) {
    if (!null_address_fails(bind, BIND_NULL_ERRNO, "bind")
        || !null_address_fails(connect, CONNECT_NULL_ERRNO, "connect")) {
        return 1;
    }

    socklen_t exact = (socklen_t)(offsetof(struct sockaddr_un, sun_path)
                                  + strlen(SOCKET_PATH) + 1);
    try_connect(exact, "exact");

    try_connect((socklen_t)sizeof(struct sockaddr_un), "padded");

    socklen_t php_style =
        (socklen_t)(offsetof(struct sockaddr_un, sun_path) + strlen(SOCKET_PATH));
    try_connect(php_style, "php-style");

    try_connect(255, "libuv-style");

    return 0;
}
