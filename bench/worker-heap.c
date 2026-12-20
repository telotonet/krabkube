#define _POSIX_C_SOURCE 200809L
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

#define PROFILE_DIR "/run/krab-churn-heap"

extern int mallctl(const char *, void *, size_t *, void *, size_t);

static void *dump_profiles(void *unused)
{
    (void)unused;
    int requests = open(PROFILE_DIR "/request", O_RDWR | O_CLOEXEC);
    if (requests < 0) {
        perror("open heap profile requests");
        return NULL;
    }

    unsigned sequence = 0;
    for (;;) {
        char request;
        ssize_t count = read(requests, &request, sizeof(request));
        if (count < 0 && errno == EINTR)
            continue;
        if (count != 1 || request != '+' || sequence >= 72)
            break;

        const char *temporary = PROFILE_DIR "/dump.tmp";
        char path[128];
        snprintf(path, sizeof(path), PROFILE_DIR "/%03u.heap", ++sequence);
        int error = mallctl("prof.dump", NULL, NULL, &temporary, sizeof(temporary));
        if (error != 0) {
            fprintf(stderr, "jemalloc prof.dump: %s\n", strerror(error));
            break;
        }
        if (rename(temporary, path) < 0) {
            perror("publish heap profile");
            break;
        }
    }

    close(requests);
    return NULL;
}

__attribute__((constructor))
static void start_profiles(void)
{
    const char *mode = getenv("KRAB_CHURN_HEAP");
    bool record = mode != NULL && strcmp(mode, "record") == 0;
    bool active;
    size_t size = sizeof(active);
    if (mallctl("prof.active", &active, &size, NULL, 0) != 0 || active != record) {
        fputs("Unexpected jemalloc profiling mode\n", stderr);
        _Exit(EXIT_FAILURE);
    }

    unsetenv("KRAB_CHURN_HEAP");
    unsetenv("LD_PRELOAD");
    unsetenv("MALLOC_CONF");
    if (!record)
        return;

    if (mkfifo(PROFILE_DIR "/request", 0600) < 0) {
        perror("create heap profile requests");
        _Exit(EXIT_FAILURE);
    }
    pthread_t thread;
    int error = pthread_create(&thread, NULL, dump_profiles, NULL);
    if (error != 0) {
        fprintf(stderr, "start heap profile thread: %s\n", strerror(error));
        _Exit(EXIT_FAILURE);
    }
    pthread_detach(thread);
}
