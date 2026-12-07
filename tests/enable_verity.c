#include <errno.h>
#include <fcntl.h>
#include <linux/fsverity.h>
#include <stdio.h>
#include <sys/ioctl.h>
#include <unistd.h>

int main(int argc, char **argv) {
    if (argc != 2) {
        return 2;
    }
    int fd = open(argv[1], O_RDONLY);
    if (fd < 0) {
        perror("open");
        return 1;
    }
    struct fsverity_enable_arg args = {
        .version = 1,
        .hash_algorithm = FS_VERITY_HASH_ALG_SHA256,
        .block_size = 4096,
    };
    int result = ioctl(fd, FS_IOC_ENABLE_VERITY, &args);
    int error = errno;
    close(fd);
    if (result == 0) {
        return 0;
    }
    if (error == EOPNOTSUPP || error == ENOTTY || error == ENOSYS) {
        return 77;
    }
    errno = error;
    perror("FS_IOC_ENABLE_VERITY");
    return 1;
}
