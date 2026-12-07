/* Test-only fsync fault injection limited to the converter and fixture directory. */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

int fsync(int fd)
{
    static int parent_syncs;
    int (*real_fsync)(int) = dlsym(RTLD_NEXT, "fsync");
    const char *parent_path = getenv("CONVERTER_SYNC_PARENT");
    const char *phase = getenv("CONVERTER_SYNC_FAIL");
    struct stat actual, parent;

    if (!parent_path || !phase ||
        (strcmp(program_invocation_short_name, "ext4-to-ntfs") &&
         strcmp(program_invocation_short_name, "ntfs-to-ext4") &&
         strcmp(program_invocation_short_name, "btrfs-converter")) ||
        fstat(fd, &actual) || stat(parent_path, &parent) ||
        actual.st_dev != parent.st_dev || actual.st_ino != parent.st_ino)
        return real_fsync(fd);

    ++parent_syncs;
    if ((!strcmp(phase, "before-rename") && parent_syncs == 1) ||
        (!strcmp(phase, "after-rename") && parent_syncs == 2)) {
        errno = EIO;
        return -1;
    }
    return real_fsync(fd);
}
