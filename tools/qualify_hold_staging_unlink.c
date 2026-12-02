/* The packaged shutdown fixture pauses one actual unlink without modifying Tempo. */
#include <fcntl.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static void hold_staged_file(const char *path) {
    const char *target = getenv("TEMPO_TEST_HELD_UPLOAD");
    if (target == NULL || strcmp(path, target) != 0) {
        return;
    }

    const char *entered = getenv("TEMPO_TEST_UNLINK_ENTERED");
    const char *release = getenv("TEMPO_TEST_UNLINK_RELEASE");
    int marker = open(entered, O_WRONLY | O_CREAT | O_EXCL, 0600);
    if (marker < 0) {
        abort();
    }
    close(marker);
    while (access(release, F_OK) != 0) {
        usleep(10000);
    }
}

#if defined(__APPLE__)
static int held_unlink(const char *path) {
    hold_staged_file(path);
    return unlink(path);
}

__attribute__((used, section("__DATA,__interpose")))
static const struct {
    const void *replacement;
    const void *original;
} unlink_interpose = {(const void *)held_unlink, (const void *)unlink};
#else
#include <dlfcn.h>

int unlink(const char *path) {
    int (*original)(const char *) = dlsym(RTLD_NEXT, "unlink");
    if (original == NULL) {
        abort();
    }
    hold_staged_file(path);
    return original(path);
}
#endif
