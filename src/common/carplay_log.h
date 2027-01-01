#pragma once

#include <sys/stat.h>
#include <unistd.h>

enum {
    CARPLAY_LOG_LIMIT = 8 * 1024 * 1024,
    CARPLAY_LAB_LOG_LIMIT = 256 * 1024
};

// The launcher appends stderr to the runtime log. Truncate in place so
// existing writers keep using the same file, including both media workers.
static inline void carplay_limit_log(off_t limit) {
    struct stat st;
    if (fstat(STDERR_FILENO, &st) == 0 && S_ISREG(st.st_mode) &&
        st.st_size > limit && ftruncate(STDERR_FILENO, 0) == 0)
        (void)lseek(STDERR_FILENO, 0, SEEK_SET);
}
