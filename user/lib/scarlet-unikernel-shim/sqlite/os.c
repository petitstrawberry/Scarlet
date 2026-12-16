/*
 * SQLite's operating system layer for a Scarlet unikernel without a file
 * system. SQLite is built with SQLITE_OS_OTHER, so it calls sqlite3_os_init
 * for the layer. Databases are in memory (":memory:"); opening a file fails.
 */
#include <sqlite3.h>
#include <sys/random.h>
#include <time.h>

static int os_open(sqlite3_vfs *vfs, sqlite3_filename name, sqlite3_file *file, int flags,
                   int *out_flags) {
    (void)vfs, (void)name, (void)flags, (void)out_flags;
    /* SQLite calls xClose on a file whose methods are set, even after xOpen
     * failed. */
    file->pMethods = 0;
    return SQLITE_CANTOPEN;
}

static int os_delete(sqlite3_vfs *vfs, const char *name, int sync_directory) {
    (void)vfs, (void)name, (void)sync_directory;
    return SQLITE_IOERR_DELETE;
}

static int os_access(sqlite3_vfs *vfs, const char *name, int flags, int *result) {
    (void)vfs, (void)name, (void)flags;
    *result = 0;
    return SQLITE_OK;
}

static int os_full_pathname(sqlite3_vfs *vfs, const char *name, int size, char *out) {
    (void)vfs;
    sqlite3_snprintf(size, out, "%s", name);
    return SQLITE_OK;
}

static int os_randomness(sqlite3_vfs *vfs, int size, char *out) {
    (void)vfs;
    ssize_t got = getrandom(out, (size_t)size, 0);
    return got < 0 ? 0 : (int)got;
}

static int os_sleep(sqlite3_vfs *vfs, int microseconds) {
    (void)vfs;
    struct timespec wait = {microseconds / 1000000, (microseconds % 1000000) * 1000L};
    nanosleep(&wait, 0);
    return microseconds;
}

/* Milliseconds since noon of 24 November 4714 BC, the Julian day epoch. */
static int os_current_time_int64(sqlite3_vfs *vfs, sqlite3_int64 *now) {
    (void)vfs;
    static const sqlite3_int64 unix_epoch = 24405875 * (sqlite3_int64)8640000;
    struct timespec time;
    clock_gettime(CLOCK_REALTIME, &time);
    *now = unix_epoch + (sqlite3_int64)time.tv_sec * 1000 + time.tv_nsec / 1000000;
    return SQLITE_OK;
}

static int os_last_error(sqlite3_vfs *vfs, int size, char *out) {
    (void)vfs, (void)size, (void)out;
    return 0;
}

int sqlite3_os_init(void) {
    static sqlite3_vfs vfs = {
        .iVersion = 2,
        .szOsFile = sizeof(sqlite3_file),
        .mxPathname = 256,
        .zName = "scarlet",
        .xOpen = os_open,
        .xDelete = os_delete,
        .xAccess = os_access,
        .xFullPathname = os_full_pathname,
        .xRandomness = os_randomness,
        .xSleep = os_sleep,
        .xGetLastError = os_last_error,
        .xCurrentTimeInt64 = os_current_time_int64,
    };
    return sqlite3_vfs_register(&vfs, 1);
}

int sqlite3_os_end(void) { return SQLITE_OK; }
