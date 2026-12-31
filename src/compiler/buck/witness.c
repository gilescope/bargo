// The witness: a library loaded into a build script, and into what it
// starts, that writes down every path they look at.
//
// A build script does not say what it reads. To key its result on what it
// depended on, bargo has to see for itself, and above all has to see what was
// looked for and NOT found: a result cached without that would still be served
// after the file had appeared.
//
// macOS only. `DYLD_INSERT_LIBRARIES` loads this into a process, and the
// `__interpose` section below has the dynamic linker send that process's calls
// to the functions here instead of to the system library's.
//
// It is in C because `open` takes a variable number of arguments, which
// stable Rust cannot declare.
//
// What it cannot see:
// - Apple's own binaries (`/bin/sh`, `/usr/bin/cc`) with SIP on: the system
//   refuses to load libraries into them and drops the request for their
//   children too.  With SIP off, the fat (arm64 + arm64e) witness loads.
// - Calls the system library makes to itself, such as the dynamic linker
//   loading a library. The common ones that matter are wrapped by name
//   (`fopen`, `realpath`, `opendir`, the search along PATH).
//
// Each path is one line, absolute, in the file `BARGO_WITNESS_LOG` names.

#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <spawn.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/attr.h>
#include <sys/stat.h>
#include <unistd.h>

#define INTERPOSE(replacement, original)                                      \
  __attribute__((used)) static const struct {                                 \
    const void *replacement_;                                                 \
    const void *original_;                                                    \
  } interpose_##original __attribute__((section("__DATA,__interpose"))) = {   \
      (const void *)(replacement), (const void *)(original)};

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
    char base[PATH_MAX];
    if (dirfd == AT_FDCWD) {
      if (getcwd(base, sizeof base) == NULL) goto done;
    } else if (fcntl(dirfd, F_GETPATH, base) == -1) {
      goto done;
    }
    used = strlcpy(line, base, sizeof line);
    if (used + 1 >= sizeof line) goto done;
    line[used++] = '/';
  }
  size_t length = strlcpy(line + used, path, sizeof line - used);
  if (used + length + 1 >= sizeof line) goto done;
  used += length;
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
  int fd = open(log, O_WRONLY | O_APPEND | O_CREAT | O_CLOEXEC, 0644);
  if (fd >= 0) {
    (void)write(fd, line, used);
    close(fd);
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
  if (path == NULL) path = "/usr/bin:/bin";
  while (*path != '\0') {
    size_t length = strcspn(path, ":");
    char candidate[PATH_MAX];
    int written = snprintf(candidate, sizeof candidate, "%.*s/%s", (int)length,
                           length == 0 ? "." : path, file);
    if (written > 0 && (size_t)written < sizeof candidate) {
      record(AT_FDCWD, candidate);
      if (access(candidate, X_OK) == 0) break;
    }
    path += length;
    if (*path == ':') path++;
  }
  errno = saved;
}

static int w_open(const char *path, int flags, ...) {
  int mode = 0;
  if (flags & O_CREAT) {
    va_list arguments;
    va_start(arguments, flags);
    mode = va_arg(arguments, int);
    va_end(arguments);
  }
  if (!makes(flags)) {
    record(AT_FDCWD, path);
    return open(path, flags, mode);
  }
  int fd = open(path, flags, mode);
  record_made(AT_FDCWD, path, fd < 0);
  return fd;
}

static int w_openat(int dirfd, const char *path, int flags, ...) {
  int mode = 0;
  if (flags & O_CREAT) {
    va_list arguments;
    va_start(arguments, flags);
    mode = va_arg(arguments, int);
    va_end(arguments);
  }
  if (!makes(flags)) {
    record(dirfd, path);
    return openat(dirfd, path, flags, mode);
  }
  int fd = openat(dirfd, path, flags, mode);
  record_made(dirfd, path, fd < 0);
  return fd;
}

static FILE *w_fopen(const char *path, const char *mode) {
  record(AT_FDCWD, path);
  return fopen(path, mode);
}

static int w_stat(const char *path, struct stat *out) {
  check(AT_FDCWD, path);
  return stat(path, out);
}

static int w_lstat(const char *path, struct stat *out) {
  check(AT_FDCWD, path);
  return lstat(path, out);
}

static int w_fstatat(int dirfd, const char *path, struct stat *out, int flags) {
  check(dirfd, path);
  return fstatat(dirfd, path, out, flags);
}

static int w_access(const char *path, int mode) {
  check(AT_FDCWD, path);
  return access(path, mode);
}

static int w_faccessat(int dirfd, const char *path, int mode, int flags) {
  check(dirfd, path);
  return faccessat(dirfd, path, mode, flags);
}

static ssize_t w_readlink(const char *path, char *out, size_t size) {
  record(AT_FDCWD, path);
  return readlink(path, out, size);
}

static ssize_t w_readlinkat(int dirfd, const char *path, char *out, size_t size) {
  record(dirfd, path);
  return readlinkat(dirfd, path, out, size);
}

static DIR *w_opendir(const char *path) {
  record(AT_FDCWD, path);
  return opendir(path);
}

static char *w_realpath(const char *path, char *resolved) {
  record(AT_FDCWD, path);
  return realpath(path, resolved);
}

static int w_getattrlist(const char *path, void *attributes, void *out,
                         size_t size, unsigned int options) {
  check(AT_FDCWD, path);
  return getattrlist(path, attributes, out, size, options);
}

static int w_execve(const char *path, char *const argv[], char *const envp[]) {
  record(AT_FDCWD, path);
  return execve(path, argv, envp);
}

static int w_execv(const char *path, char *const argv[]) {
  record(AT_FDCWD, path);
  return execv(path, argv);
}

static int w_execvp(const char *file, char *const argv[]) {
  record_search(file);
  return execvp(file, argv);
}

static int w_posix_spawn(pid_t *pid, const char *path,
                         const posix_spawn_file_actions_t *actions,
                         const posix_spawnattr_t *attributes,
                         char *const argv[], char *const envp[]) {
  record(AT_FDCWD, path);
  return posix_spawn(pid, path, actions, attributes, argv, envp);
}

static int w_posix_spawnp(pid_t *pid, const char *file,
                          const posix_spawn_file_actions_t *actions,
                          const posix_spawnattr_t *attributes,
                          char *const argv[], char *const envp[]) {
  record_search(file);
  return posix_spawnp(pid, file, actions, attributes, argv, envp);
}

INTERPOSE(w_open, open)
INTERPOSE(w_openat, openat)
INTERPOSE(w_fopen, fopen)
INTERPOSE(w_stat, stat)
INTERPOSE(w_lstat, lstat)
INTERPOSE(w_fstatat, fstatat)
INTERPOSE(w_access, access)
INTERPOSE(w_faccessat, faccessat)
INTERPOSE(w_readlink, readlink)
INTERPOSE(w_readlinkat, readlinkat)
INTERPOSE(w_opendir, opendir)
INTERPOSE(w_realpath, realpath)
INTERPOSE(w_getattrlist, getattrlist)
INTERPOSE(w_execve, execve)
INTERPOSE(w_execv, execv)
INTERPOSE(w_execvp, execvp)
INTERPOSE(w_posix_spawn, posix_spawn)
INTERPOSE(w_posix_spawnp, posix_spawnp)
