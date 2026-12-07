/* Inject interruption into one disposable block device in the native converter. */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

struct write_backup {
    struct write_backup *next;
    off64_t offset;
    size_t size;
    char bytes[];
};

static struct write_backup *pending;
static unsigned long writes;
static ssize_t (*real_pwrite64)(int, const void *, size_t, off64_t);
static int (*real_fsync)(int);

static int is_fixture(int fd)
{
    const char *path = getenv("CONVERTER_FAULT_DEVICE");
    struct stat opened, target;
    return path && !strcmp(program_invocation_short_name, "btrfs-convert")
        && !fstat(fd, &opened) && !stat(path, &target) && S_ISBLK(opened.st_mode)
        && S_ISBLK(target.st_mode) && opened.st_rdev == target.st_rdev;
}

static void clear_pending(void)
{
    while (pending) {
        struct write_backup *next = pending->next;
        free(pending);
        pending = next;
    }
}

static void discard_unflushed(int fd)
{
    for (struct write_backup *backup = pending; backup; backup = backup->next) {
        if (real_pwrite64(fd, backup->bytes, backup->size, backup->offset) != (ssize_t)backup->size)
            _exit(78);
    }
}

static void stop_at_write(int fd, const void *buf, size_t count, off64_t offset, const char *policy)
{
    if (!strcmp(policy, "flushed")) {
        discard_unflushed(fd);
    } else if (!strcmp(policy, "partial")) {
        size_t persisted = count < 512 ? count : 512;
        if (persisted && real_pwrite64(fd, buf, persisted, offset) != (ssize_t)persisted)
            _exit(78);
    }
    if (real_fsync(fd))
        _exit(78);
    _exit(77);
}

ssize_t pwrite64(int fd, const void *buf, size_t count, off64_t offset)
{
    const char *at = getenv("CONVERTER_FAULT_AT");
    const char *policy = getenv("CONVERTER_FAULT_POLICY");
    if (!real_pwrite64)
        real_pwrite64 = dlsym(RTLD_NEXT, "pwrite64");
    if (!real_fsync)
        real_fsync = dlsym(RTLD_NEXT, "fsync");
    if (!at || !policy || !is_fixture(fd))
        return real_pwrite64(fd, buf, count, offset);

    if (++writes == strtoul(at, NULL, 10))
        stop_at_write(fd, buf, count, offset, policy);

    if (!strcmp(policy, "flushed")) {
        struct write_backup *backup = malloc(sizeof(*backup) + count);
        if (!backup || pread64(fd, backup->bytes, count, offset) != (ssize_t)count)
            _exit(78);
        backup->offset = offset;
        backup->size = count;
        backup->next = pending;
        pending = backup;
    }
    return real_pwrite64(fd, buf, count, offset);
}

ssize_t pwrite(int fd, const void *buf, size_t count, off_t offset)
{
    return pwrite64(fd, buf, count, offset);
}

int fsync(int fd)
{
    if (!real_fsync)
        real_fsync = dlsym(RTLD_NEXT, "fsync");
    int result = real_fsync(fd);
    if (!result && is_fixture(fd))
        clear_pending();
    return result;
}
