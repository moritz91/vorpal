// LD_PRELOAD shim: runs $PC_HOOK after every fsync/fdatasync and before and after every rename
// of the process under test (one at a time), as if power failed there. PC_NOSYNC=1 turns the
// syncs into no-ops: the control, which must show damage.
#define _GNU_SOURCE
#include <dlfcn.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>
static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
static int n, every, nosync; static const char *hook; static __thread int inside;
__attribute__((constructor)) static void init(void) {
  hook = getenv("PC_HOOK"); const char *q = getenv("PC_NOSYNC"); nosync = q ? atoi(q) : 0;
  const char *e = getenv("PC_EVERY"); every = e ? atoi(e) : 1; if (every < 1) every = 1;
}
static void point(const char *what, const char *path) {
  if (!hook || inside) return;
  pthread_mutex_lock(&lock); inside = 1;
  int always = !strncmp(what, "rename", 6);
  if (always || n % every == 0) {
    char num[16]; snprintf(num, sizeof num, "%d", n);
    char *argv[] = {(char *)hook, num, (char *)what, (char *)(path ? path : "?"), 0};
    char *envp[] = {"PATH=/usr/sbin:/usr/bin:/sbin:/bin", 0};
    pid_t pid = fork(); int st = 1;
    if (pid == 0) { execve(hook, argv, envp); _exit(127); }
    if (pid > 0) waitpid(pid, &st, 0);
    if (st != 0) fprintf(stderr, "hook failed at %d\n", n);
  }
  n++; inside = 0; pthread_mutex_unlock(&lock);
}
static const char *fdpath(int fd, char *b, size_t s) { char l[64]; snprintf(l, sizeof l, "/proc/self/fd/%d", fd); ssize_t r = readlink(l, b, s - 1); if (r < 0) r = 0; b[r] = 0; return b; }
#define REAL(name) static __typeof__(&name) real; if (!real) real = (__typeof__(&name))dlsym(RTLD_NEXT, #name)
int fsync(int fd) { REAL(fsync); char b[512]; fdpath(fd, b, sizeof b); struct stat st; int file = fstat(fd, &st) == 0 && S_ISREG(st.st_mode); int r = nosync == 1 || (nosync == 2 && file && !strstr(b, "CURRENT")) ? 0 : real(fd); point("fsync", b); return r; }
int fdatasync(int fd) { REAL(fdatasync); int r = nosync ? 0 : real(fd); char b[512]; point("fdatasync", fdpath(fd, b, sizeof b)); return r; }
int rename(const char *a, const char *c) { REAL(rename); point("rename-before", c); int r = real(a, c); int e = 0; (void)e; point("rename-after", c); return r; }
