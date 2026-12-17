/*
 * Checks of files, for an image that has them: opening a file is what makes
 * `cargo scarlet` select the kernel's file system component. Returns the
 * number of failed checks.
 */
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/statfs.h>
#include <unistd.h>

static int failures;

static void check(const char *name, int ok) {
    failures += !ok;
    printf("%s %s\n", ok ? "ok  " : "FAIL", name);
}

static void check_stream(void) {
    FILE *file = fopen("/notes.txt", "w");
    check("fopen for writing", file != 0);
    if (!file) {
        return;
    }
    check("fprintf", fprintf(file, "line %d\nline %d\n", 1, 2) == 14);
    check("fclose", fclose(file) == 0);

    char line[32] = "";
    file = fopen("/notes.txt", "r");
    check("fopen for reading", file != 0);
    if (!file) {
        return;
    }
    check("fgets", fgets(line, sizeof(line), file) && !strcmp(line, "line 1\n"));
    check("fseek and ftell", fseek(file, 0, SEEK_END) == 0 && ftell(file) == 14);
    fclose(file);

    file = fopen("/notes.txt", "a");
    fputs("line 3\n", file);
    fclose(file);
    struct stat st;
    check("append and stat", stat("/notes.txt", &st) == 0 && st.st_size == 21 &&
                                 S_ISREG(st.st_mode));
    check("a missing file", fopen("/missing", "r") == 0 && errno == ENOENT);
}

static void check_descriptors(void) {
    int fd = open("/data.bin", O_RDWR | O_CREAT | O_EXCL, 0600);
    check("open creates", fd >= 0);
    check("open refuses an existing file",
          open("/data.bin", O_RDWR | O_CREAT | O_EXCL, 0600) < 0 && errno == EEXIST);
    char block[8192], back[8192];
    for (size_t i = 0; i < sizeof(block); i++) {
        block[i] = (char)(i * 31);
    }
    check("write", write(fd, block, sizeof(block)) == (ssize_t)sizeof(block));
    check("pread", pread(fd, back, 100, 5000) == 100 && !memcmp(back, block + 5000, 100));
    check("pwrite", pwrite(fd, "xyz", 3, 10) == 3);
    check("lseek", lseek(fd, 10, SEEK_SET) == 10);
    check("read", read(fd, back, 3) == 3 && !memcmp(back, "xyz", 3));
    check("ftruncate", ftruncate(fd, 100) == 0 && lseek(fd, 0, SEEK_END) == 100);
    check("fsync", fsync(fd) == 0);

    int copy = dup(fd);
    check("dup shares the offset", copy >= 0 && lseek(copy, 0, SEEK_CUR) == 100);
    close(copy);

    char *map = mmap(0, 4096, PROT_READ, MAP_PRIVATE, fd, 0);
    check("mmap of a file", map != MAP_FAILED && !memcmp(map + 10, "xyz", 3));
    if (map != MAP_FAILED) {
        munmap(map, 4096);
    }
    check("close", close(fd) == 0);
    check("read after close", read(fd, back, 1) < 0 && errno == EBADF);
}

static void check_names(void) {
    check("mkdir", mkdir("/dir", 0755) == 0);
    check("mkdir twice", mkdir("/dir", 0755) < 0 && errno == EEXIST);
    check("rename", rename("/data.bin", "/dir/data.bin") == 0);
    check("access", access("/dir/data.bin", R_OK) == 0 && access("/data.bin", F_OK) < 0);
    check("symlink", symlink("data.bin", "/dir/link") == 0);
    char target[32] = "";
    check("readlink", readlink("/dir/link", target, sizeof(target)) == 8 &&
                          !strcmp(target, "data.bin"));
    struct stat st;
    check("stat follows a link", stat("/dir/link", &st) == 0 && st.st_size == 100);
    check("lstat does not", lstat("/dir/link", &st) == 0 && S_ISLNK(st.st_mode));

    char cwd[64] = "";
    check("chdir", chdir("/dir") == 0 && getcwd(cwd, sizeof(cwd)) && !strcmp(cwd, "/dir"));
    check("a relative name", stat("data.bin", &st) == 0);
    chdir("/");

    int seen = 0, extra = 0;
    DIR *dir = opendir("/dir");
    check("opendir", dir != 0);
    for (struct dirent *entry; dir && (entry = readdir(dir));) {
        if (!strcmp(entry->d_name, "data.bin") || !strcmp(entry->d_name, "link")) {
            seen++;
        } else if (strcmp(entry->d_name, ".") && strcmp(entry->d_name, "..")) {
            extra++;
        }
    }
    if (dir) {
        closedir(dir);
    }
    check("readdir", seen == 2 && extra == 0);

    check("rmdir refuses a full directory", rmdir("/dir") < 0 && errno == ENOTEMPTY);
    check("unlink", unlink("/dir/link") == 0 && unlink("/dir/data.bin") == 0);
    check("rmdir", rmdir("/dir") == 0 && stat("/dir", &st) < 0 && errno == ENOENT);
    check("remove", remove("/notes.txt") == 0);
}

static void check_mounts(void) {
    struct statfs fs;
    check("statfs", statfs("/", &fs) == 0 && fs.f_bsize > 0);
    check("mount point", mkdir("/mnt", 0755) == 0);
    check("mount tmpfs", mount("none", "/mnt", "tmpfs", 0, 0) == 0);
    FILE *file = fopen("/mnt/file", "w");
    check("a file on the mount", file != 0);
    if (file) {
        fclose(file);
    }
    /* The kernel only unmounts lazily. */
    check("umount", umount2("/mnt", MNT_DETACH) == 0 && access("/mnt/file", F_OK) < 0);
    check("rmdir of the mount point", rmdir("/mnt") == 0);
}

int check_files(void) {
    check_stream();
    check_descriptors();
    check_names();
    check_mounts();
    return failures;
}
