// Phase counters for the Senate transcript benchmark, preloaded with
// DYLD_INSERT_LIBRARIES. Reads: bytes and calls returned by read/pread/
// readv/preadv on transcript files (paths under $BENCH_PREFIX containing
// /sessions/, /projects/ or /conversations/, including SQLite WAL and shm).
// Allocations: calls, bytes requested and peak live bytes (malloc_size).
// A stderr write starting "BENCH-MARK <label>" prints one BENCH-STAT line
// for the phase since the previous marker and resets the counters.
#include <fcntl.h>
#include <libproc.h>
#include <limits.h>
#include <malloc/malloc.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/resource.h>
#include <sys/uio.h>
#include <unistd.h>

static _Atomic uint64_t read_bytes, read_calls, alloc_calls, alloc_bytes;
static _Atomic int64_t live, peak;
static double cpu_mark;
static uint64_t disk_mark;

static int wanted(const char *path) {
  const char *prefix = getenv("BENCH_PREFIX");
  if (!prefix || strncmp(path, prefix, strlen(prefix)) != 0) return 0;
  return strstr(path, "/sessions/") || strstr(path, "/projects/") || strstr(path, "/conversations/");
}
static void note(int fd, ssize_t n) {
  if (n <= 0) return;
  char path[PATH_MAX];
  if (fcntl(fd, F_GETPATH, path) == -1 || !wanted(path)) return;
  atomic_fetch_add(&read_bytes, (uint64_t)n);
  atomic_fetch_add(&read_calls, 1);
}
static void grow(void *p, size_t asked) {
  if (!p) return;
  atomic_fetch_add(&alloc_calls, 1);
  atomic_fetch_add(&alloc_bytes, asked);
  int64_t now = atomic_fetch_add(&live, (int64_t)malloc_size(p)) + (int64_t)malloc_size(p);
  int64_t old = atomic_load(&peak);
  while (now > old && !atomic_compare_exchange_weak(&peak, &old, now)) {}
}
static void shrink(void *p) { if (p) atomic_fetch_sub(&live, (int64_t)malloc_size(p)); }

static ssize_t my_read(int fd, void *b, size_t n) { ssize_t r = read(fd, b, n); note(fd, r); return r; }
static ssize_t my_pread(int fd, void *b, size_t n, off_t o) { ssize_t r = pread(fd, b, n, o); note(fd, r); return r; }
static ssize_t my_readv(int fd, const struct iovec *v, int c) { ssize_t r = readv(fd, v, c); note(fd, r); return r; }
static ssize_t my_preadv(int fd, const struct iovec *v, int c, off_t o) { ssize_t r = preadv(fd, v, c, o); note(fd, r); return r; }
static void *my_malloc(size_t n) { void *p = malloc(n); grow(p, n); return p; }
static void *my_calloc(size_t c, size_t n) { void *p = calloc(c, n); grow(p, c * n); return p; }
static void *my_realloc(void *q, size_t n) {
  size_t before = q ? malloc_size(q) : 0;
  void *p = realloc(q, n);
  if (p) { atomic_fetch_sub(&live, (int64_t)before); grow(p, n); }
  return p;
}
static int my_posix_memalign(void **out, size_t a, size_t n) {
  int r = posix_memalign(out, a, n);
  if (r == 0) grow(*out, n);
  return r;
}
static void my_free(void *p) { shrink(p); free(p); }

static double cpu(void) {
  struct rusage u;
  getrusage(RUSAGE_SELF, &u);
  return u.ru_utime.tv_sec + u.ru_stime.tv_sec + (u.ru_utime.tv_usec + u.ru_stime.tv_usec) / 1e6;
}
static uint64_t disk(void) {
  struct rusage_info_v2 info;
  if (proc_pid_rusage(getpid(), RUSAGE_INFO_V2, (rusage_info_t *)&info) != 0) return 0;
  return info.ri_diskio_bytesread;
}
static long maxrss(void) { struct rusage u; getrusage(RUSAGE_SELF, &u); return u.ru_maxrss; }

static ssize_t my_write(int fd, const void *b, size_t n) {
  static const char mark[] = "BENCH-MARK ";
  size_t m = sizeof mark - 1;
  if (fd == 2 && n > m && memcmp(b, mark, m) == 0) {
    char label[64];
    size_t len = n - m < sizeof label - 1 ? n - m : sizeof label - 1;
    memcpy(label, (const char *)b + m, len);
    label[len] = 0;
    label[strcspn(label, "\n")] = 0;
    double c = cpu();
    uint64_t d = disk();
    char line[512];
    int k = snprintf(line, sizeof line,
        "BENCH-STAT %s read_bytes=%llu read_calls=%llu alloc_calls=%llu alloc_bytes=%llu peak_live=%lld cpu_us=%.0f disk_bytes=%llu maxrss=%ld\n",
        label, (unsigned long long)atomic_exchange(&read_bytes, 0),
        (unsigned long long)atomic_exchange(&read_calls, 0),
        (unsigned long long)atomic_exchange(&alloc_calls, 0),
        (unsigned long long)atomic_exchange(&alloc_bytes, 0),
        (long long)(atomic_exchange(&peak, atomic_load(&live)) - 0),
        (c - cpu_mark) * 1e6, (unsigned long long)(d - disk_mark), maxrss());
    cpu_mark = c;
    disk_mark = d;
    write(2, line, (size_t)k);
    return (ssize_t)n;
  }
  return write(fd, b, n);
}

#define INTERPOSE(a, b) __attribute__((used)) static struct { const void *n; const void *o; } \
  _i_##b __attribute__((section("__DATA,__interpose"))) = { (const void *)&a, (const void *)&b };
INTERPOSE(my_read, read)
INTERPOSE(my_pread, pread)
INTERPOSE(my_readv, readv)
INTERPOSE(my_preadv, preadv)
INTERPOSE(my_write, write)
INTERPOSE(my_malloc, malloc)
INTERPOSE(my_calloc, calloc)
INTERPOSE(my_realloc, realloc)
INTERPOSE(my_posix_memalign, posix_memalign)
INTERPOSE(my_free, free)
