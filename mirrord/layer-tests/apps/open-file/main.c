#include <fcntl.h>

int main() {
    int fd = open("/etc/hosts", O_RDONLY);
    return fd >= 0 ? 0 : 1;
}
