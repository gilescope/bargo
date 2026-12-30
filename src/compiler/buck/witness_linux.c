// The witness on Linux: see `witness.c` for what it is for. Same log, same
// format, one absolute path a line in the file `BARGO_WITNESS_LOG` names.
//
// `LD_PRELOAD` loads this into a process ahead of the C library, so the
// dynamic linker resolves the process's calls to the functions here, each of
// which writes the path down and calls the next definition (`RTLD_NEXT`).
// Calls made inside this library resolve here too, so writing the log uses
// raw system calls, never the wrapped functions.
//
// What it cannot see:
// - Statically linked programs (musl, Go), which have no dynamic linker to
//   load it, and programs that make system calls themselves.
// - Libraries the dynamic linker loads, and the C library's calls to itself.
//
// Wrapped by every name glibc has had for each call: `stat` was `__xstat`
// before 2.33, and `_FORTIFY_SOURCE` turns `open` into `__open_2`.

#define _GNU_SOURCE
#include <dirent.h>
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <spawn.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <unistd.h>

// Copies `from` after `used` bytes of `to`; the new length, or `size` if it
// did not fit.
static size_t append(char *to, size_t used, size_t size, const char *from) {
  size_t length = strlen(from);
  if (used + length + 1 >= size) return size;
  memcpy(to + used, from, length);
  return used + length;
}

// Writes down `path`, which is relative to `dirfd` unless it is absolute,
// after `mark` unless that is 0: `?` if it was only looked at without reading
// what it holds, as `stat` and `access` do, `+` if this process made it. Never
// changes `errno`: callers read it after the call this precedes or follows.
static void record_as(int dirfd, const char *path, char mark) {
  if (path == NULL || path[0] == '\0') return;
  const char *log = getenv("BARGO_WITNESS_LOG");
  if (log == NULL) return;
  int saved = errno;
  char line[2 * PATH_MAX + 2];
  size_t used = 0;
  if (path[0] != '/') {
    if (dirfd == AT_FDCWD) {
      if (syscall(SYS_getcwd, line, sizeof line) <= 0) goto done;
      used = strlen(line);
    } else {
      char link[64];
      snprintf(link, sizeof link, "/proc/self/fd/%d", dirfd);
      long got = syscall(SYS_readlinkat, AT_FDCWD, link, line, PATH_MAX);
      if (got <= 0) goto done;
      used = (size_t)got;
    }
    if (used + 1 >= sizeof line) goto done;
    line[used++] = '/';
  }
  used = append(line, used, sizeof line, path);
  if (used >= sizeof line) goto done;
  // One path a line: a path with a newline in it cannot be written down.
  if (memchr(line, '\n', used) != NULL) goto done;
  if (mark != 0) {
    if (used + 2 >= sizeof line) goto done;
    memmove(line + 1, line, used++);
    line[0] = mark;
  }
  line[used++] = '\n';
  // Opened each time rather than kept: a process may close or reuse any
  // descriptor it did not open itself. One `write` to a file opened for
  // appending is atomic, so processes writing at once do not interleave.
  long fd = syscall(SYS_openat, AT_FDCWD, log,
                    O_WRONLY | O_APPEND | O_CREAT | O_CLOEXEC, 0644);
  if (fd >= 0) {
    (void)syscall(SYS_write, fd, line, used);
    (void)syscall(SYS_close, fd);
  }
done:
  errno = saved;
}

// What was opened, listed or run: keyed by what it holds.
static void record(int dirfd, const char *path) { record_as(dirfd, path, 0); }

// What was only checked: keyed by whether it is there, and as what.
static void check(int dirfd, const char *path) { record_as(dirfd, path, '?'); }

// Whether `flags` open a file only by making it.
static int makes(int flags) {
  return (flags & (O_CREAT | O_EXCL)) == (O_CREAT | O_EXCL);
}

// Writes down what a call that `makes` a file came to, once it has: `failed`,
// it learned that something is there, or that a directory is not. That is
// written instead of the file: its name may be random, never tried again.
static void record_made(int dirfd, const char *path, int failed) {
  if (!failed) {
    record_as(dirfd, path, '+');
    return;
  }
  if (errno != ENOENT || path == NULL) {
    check(dirfd, path);
    return;
  }
  char parent[PATH_MAX];
  size_t length = strlen(path);
  if (length >= sizeof parent) return;
  memcpy(parent, path, length + 1);
  char *slash = strrchr(parent, '/');
  if (slash == NULL) {
    check(dirfd, ".");
    return;
  }
  slash[slash == parent] = '\0';
  check(dirfd, parent);
}

// Writes down where `file` is looked for, as `execvp` looks: each directory
// on PATH in turn until one has it.
static void record_search(const char *file) {
  if (file == NULL) return;
  if (strchr(file, '/') != NULL) {
    record(AT_FDCWD, file);
    return;
  }
  int saved = errno;
  const char *path = getenv("PATH");
  if (path == NULL) path = "/usr/local/bin:/usr/bin:/bin";
  while (*path != '\0') {
    size_t length = strcspn(path, ":");
    char candidate[PATH_MAX];
    int written = snprintf(candidate, sizeof candidate, "%.*s/%s", (int)length,
                           length == 0 ? "." : path, file);
    if (written > 0 && (size_t)written < sizeof candidate) {
      record(AT_FDCWD, candidate);
      if (syscall(SYS_faccessat, AT_FDCWD, candidate, X_OK) == 0) break;
    }
    path += length;
    if (*path == ':') path++;
  }
  errno = saved;
}

// The next definition of `name`, looked up once.
#define NEXT(type, name)                                \
  static __typeof__(type) next_ = NULL;                 \
  if (next_ == NULL) next_ = (__typeof__(type))dlsym(RTLD_NEXT, name); \
  if (next_ == NULL) {                                  \
    errno = ENOSYS;                                     \
    return failed;                                      \
  }

// `open`'s mode is only there when a file may be created.
#define MODE(flags)                                                  \
  mode_t mode = 0;                                                   \
  if ((flags & O_CREAT) || (flags & O_TMPFILE) == O_TMPFILE) {       \
    va_list arguments;                                               \
    va_start(arguments, flags);                                      \
    mode = va_arg(arguments, mode_t);                                \
    va_end(arguments);                                               \
  }

#define WRAP_OPEN(name)                                         \
  int w_##name(const char *path, int flags, ...) __asm__(#name);  \
  int w_##name(const char *path, int flags, ...) {                  \
    MODE(flags)                                                 \
    const int failed = -1;                                      \
    NEXT(int (*)(const char *, int, ...), #name)                \
    if (!makes(flags)) {                                        \
      record(AT_FDCWD, path);                                   \
      return next_(path, flags, mode);                          \
    }                                                           \
    int fd = next_(path, flags, mode);                          \
    record_made(AT_FDCWD, path, fd < 0);                        \
    return fd;                                                  \
  }
WRAP_OPEN(open)
WRAP_OPEN(open64)

#define WRAP_OPENAT(name)                                       \
  int w_##name(int dirfd, const char *path, int flags, ...) __asm__(#name);  \
  int w_##name(int dirfd, const char *path, int flags, ...) {       \
    MODE(flags)                                                 \
    const int failed = -1;                                      \
    NEXT(int (*)(int, const char *, int, ...), #name)           \
    if (!makes(flags)) {                                        \
      record(dirfd, path);                                      \
      return next_(dirfd, path, flags, mode);                   \
    }                                                           \
    int fd = next_(dirfd, path, flags, mode);                   \
    record_made(dirfd, path, fd < 0);                           \
    return fd;                                                  \
  }
WRAP_OPENAT(openat)
WRAP_OPENAT(openat64)

#define WRAP_OPEN_2(name)                                       \
  int w_##name(const char *path, int flags) __asm__(#name);  \
  int w_##name(const char *path, int flags) {                       \
    const int failed = -1;                                      \
    NEXT(int (*)(const char *, int), #name)                     \
    record(AT_FDCWD, path);                                     \
    return next_(path, flags);                                  \
  }
WRAP_OPEN_2(__open_2)
WRAP_OPEN_2(__open64_2)

#define WRAP_OPENAT_2(name)                                     \
  int w_##name(int dirfd, const char *path, int flags) __asm__(#name);  \
  int w_##name(int dirfd, const char *path, int flags) {            \
    const int failed = -1;                                      \
    NEXT(int (*)(int, const char *, int), #name)                \
    record(dirfd, path);                                        \
    return next_(dirfd, path, flags);                           \
  }
WRAP_OPENAT_2(__openat_2)
WRAP_OPENAT_2(__openat64_2)

#define WRAP_FOPEN(name)                                        \
  FILE *name(const char *path, const char *how) {               \
    FILE *const failed = NULL;                                  \
    NEXT(FILE * (*)(const char *, const char *), #name)         \
    record(AT_FDCWD, path);                                     \
    return next_(path, how);                                    \
  }
WRAP_FOPEN(fopen)
WRAP_FOPEN(fopen64)

// The stat family, by path, whatever the struct: it is passed through.
#define WRAP_PATH(name)                                         \
  int w_##name(const char *path, void *out) __asm__(#name);  \
  int w_##name(const char *path, void *out) {                       \
    const int failed = -1;                                      \
    NEXT(int (*)(const char *, void *), #name)                  \
    check(AT_FDCWD, path);                                     \
    return next_(path, out);                                    \
  }
WRAP_PATH(stat)
WRAP_PATH(stat64)
WRAP_PATH(lstat)
WRAP_PATH(lstat64)

#define WRAP_AT(name)                                                \
  int w_##name(int dirfd, const char *path, void *out, int flags) __asm__(#name);  \
  int w_##name(int dirfd, const char *path, void *out, int flags) {      \
    const int failed = -1;                                           \
    NEXT(int (*)(int, const char *, void *, int), #name)             \
    check(dirfd, path);                                             \
    return next_(dirfd, path, out, flags);                           \
  }
WRAP_AT(fstatat)
WRAP_AT(fstatat64)

#define WRAP_XSTAT(name)                                             \
  int w_##name(int version, const char *path, void *out) __asm__(#name);  \
  int w_##name(int version, const char *path, void *out) {               \
    const int failed = -1;                                           \
    NEXT(int (*)(int, const char *, void *), #name)                  \
    check(AT_FDCWD, path);                                          \
    return next_(version, path, out);                                \
  }
WRAP_XSTAT(__xstat)
WRAP_XSTAT(__xstat64)
WRAP_XSTAT(__lxstat)
WRAP_XSTAT(__lxstat64)

#define WRAP_FXSTATAT(name)                                                  \
  int w_##name(int version, int dirfd, const char *path, void *out, int flags) __asm__(#name);  \
  int w_##name(int version, int dirfd, const char *path, void *out, int flags) { \
    const int failed = -1;                                                   \
    NEXT(int (*)(int, int, const char *, void *, int), #name)                \
    check(dirfd, path);                                                     \
    return next_(version, dirfd, path, out, flags);                          \
  }
WRAP_FXSTATAT(__fxstatat)
WRAP_FXSTATAT(__fxstatat64)

int w_statx(int dirfd, const char *path, int flags, unsigned int mask,
          void *out) __asm__("statx");
int w_statx(int dirfd, const char *path, int flags, unsigned int mask,
          void *out) {
  const int failed = -1;
  NEXT(int (*)(int, const char *, int, unsigned int, void *), "statx")
  check(dirfd, path);
  return next_(dirfd, path, flags, mask, out);
}

int w_access(const char *path, int mode) __asm__("access");
int w_access(const char *path, int mode) {
  const int failed = -1;
  NEXT(int (*)(const char *, int), "access")
  check(AT_FDCWD, path);
  return next_(path, mode);
}

int w_faccessat(int dirfd, const char *path, int mode, int flags) __asm__("faccessat");
int w_faccessat(int dirfd, const char *path, int mode, int flags) {
  const int failed = -1;
  NEXT(int (*)(int, const char *, int, int), "faccessat")
  check(dirfd, path);
  return next_(dirfd, path, mode, flags);
}

ssize_t w_readlink(const char *path, char *out, size_t size) __asm__("readlink");
ssize_t w_readlink(const char *path, char *out, size_t size) {
  const ssize_t failed = -1;
  NEXT(ssize_t (*)(const char *, char *, size_t), "readlink")
  record(AT_FDCWD, path);
  return next_(path, out, size);
}

ssize_t w_readlinkat(int dirfd, const char *path, char *out, size_t size) __asm__("readlinkat");
ssize_t w_readlinkat(int dirfd, const char *path, char *out, size_t size) {
  const ssize_t failed = -1;
  NEXT(ssize_t (*)(int, const char *, char *, size_t), "readlinkat")
  record(dirfd, path);
  return next_(dirfd, path, out, size);
}

DIR *w_opendir(const char *path) __asm__("opendir");
DIR *w_opendir(const char *path) {
  DIR *const failed = NULL;
  NEXT(DIR * (*)(const char *), "opendir")
  record(AT_FDCWD, path);
  return next_(path);
}

char *w_realpath(const char *path, char *resolved) __asm__("realpath");
char *w_realpath(const char *path, char *resolved) {
  char *const failed = NULL;
  NEXT(char *(*)(const char *, char *), "realpath")
  record(AT_FDCWD, path);
  return next_(path, resolved);
}

int w_execve(const char *path, char *const argv[], char *const envp[]) __asm__("execve");
int w_execve(const char *path, char *const argv[], char *const envp[]) {
  const int failed = -1;
  NEXT(int (*)(const char *, char *const[], char *const[]), "execve")
  record(AT_FDCWD, path);
  return next_(path, argv, envp);
}

int w_execv(const char *path, char *const argv[]) __asm__("execv");
int w_execv(const char *path, char *const argv[]) {
  const int failed = -1;
  NEXT(int (*)(const char *, char *const[]), "execv")
  record(AT_FDCWD, path);
  return next_(path, argv);
}

int w_execvp(const char *file, char *const argv[]) __asm__("execvp");
int w_execvp(const char *file, char *const argv[]) {
  const int failed = -1;
  NEXT(int (*)(const char *, char *const[]), "execvp")
  record_search(file);
  return next_(file, argv);
}

int w_execvpe(const char *file, char *const argv[], char *const envp[]) __asm__("execvpe");
int w_execvpe(const char *file, char *const argv[], char *const envp[]) {
  const int failed = -1;
  NEXT(int (*)(const char *, char *const[], char *const[]), "execvpe")
  record_search(file);
  return next_(file, argv, envp);
}

typedef int (*spawn_fn)(pid_t *, const char *,
                        const posix_spawn_file_actions_t *,
                        const posix_spawnattr_t *, char *const[],
                        char *const[]);

int w_posix_spawn(pid_t *pid, const char *path,
                const posix_spawn_file_actions_t *actions,
                const posix_spawnattr_t *attributes, char *const argv[],
                char *const envp[]) __asm__("posix_spawn");
int w_posix_spawn(pid_t *pid, const char *path,
                const posix_spawn_file_actions_t *actions,
                const posix_spawnattr_t *attributes, char *const argv[],
                char *const envp[]) {
  // posix_spawn returns the error, not -1.
  const int failed = ENOSYS;
  NEXT(spawn_fn, "posix_spawn")
  record(AT_FDCWD, path);
  return next_(pid, path, actions, attributes, argv, envp);
}

int w_posix_spawnp(pid_t *pid, const char *file,
                 const posix_spawn_file_actions_t *actions,
                 const posix_spawnattr_t *attributes, char *const argv[],
                 char *const envp[]) __asm__("posix_spawnp");
int w_posix_spawnp(pid_t *pid, const char *file,
                 const posix_spawn_file_actions_t *actions,
                 const posix_spawnattr_t *attributes, char *const argv[],
                 char *const envp[]) {
  const int failed = ENOSYS;
  NEXT(spawn_fn, "posix_spawnp")
  record_search(file);
  return next_(pid, file, actions, attributes, argv, envp);
}
