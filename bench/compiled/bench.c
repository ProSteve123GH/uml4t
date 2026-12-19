/*
 * bench.c - compiled micro-benchmarks for the UML4T benchmark harness.
 *
 * Built once as a static aarch64 musl binary with Zig (see bench/build.sh),
 * so the very same executable runs on the Termux host and inside the UML
 * guest (Ubuntu/glibc), independent of either side's libc.
 *
 * Usage:  bench [list|all|<case>]
 *
 * Environment:
 *   REP          repetitions per case (default 1)
 *   THREADS      threads for int_multi (default min(nproc, 8))
 *   MIX          thread_mix worker kinds: cpu_cpu, cpu_sys (default), sys_sys
 *   BENCH_WORK   scratch directory (default $TMPDIR, then /tmp)
 *   BENCH_CASES  comma/space-separated cases for 'all' (default: every case)
 *
 * Every sample is printed as:
 *   CASE <name> <rep> <value_ns>
 * Bandwidth cases also print a metadata comment so MB/s can be derived:
 *   # <name> bytes <n>
 *
 * All timings use clock_gettime(CLOCK_MONOTONIC) (wall time).
 */

#define _GNU_SOURCE
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#ifndef PATH_MAX
#define PATH_MAX 4096
#endif

#define MIB ((long long)1024 * 1024)

/* ------------------------------------------------------------------ util --- */

static long long now_ns(void)
{
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (long long)ts.tv_sec * 1000000000LL + ts.tv_nsec;
}

static void emit(const char *name, int rep, long long ns)
{
    printf("CASE %s %d %lld\n", name, rep, ns);
    fflush(stdout);
}

static long env_long(const char *name, long dflt)
{
    const char *s = getenv(name);
    char *end;
    long v;

    if (s == NULL || *s == '\0')
        return dflt;
    errno = 0;
    v = strtol(s, &end, 10);
    if (errno != 0 || *end != '\0' || v <= 0)
        return dflt;
    return v;
}

static long thread_count(void)
{
    long n = sysconf(_SC_NPROCESSORS_ONLN);
    long t;

    if (n < 1)
        n = 1;
    if (n > 8)
        n = 8;
    t = env_long("THREADS", n);
    if (t > 64)
        t = 64;
    return t;
}

/* Scratch directory: one private mkdtemp subdir under BENCH_WORK, removed
 * after every case (and via atexit on fatal errors). */
static char work_dir[PATH_MAX];

static void work_cleanup(void)
{
    DIR *d;
    struct dirent *e;
    char path[PATH_MAX];

    if (work_dir[0] == '\0')
        return;
    d = opendir(work_dir);
    if (d != NULL) {
        while ((e = readdir(d)) != NULL) {
            if (strcmp(e->d_name, ".") == 0 || strcmp(e->d_name, "..") == 0)
                continue;
            snprintf(path, sizeof path, "%s/%s", work_dir, e->d_name);
            unlink(path);
        }
        closedir(d);
    }
    rmdir(work_dir);
    work_dir[0] = '\0';
}

static void work_setup(void)
{
    const char *base = getenv("BENCH_WORK");
    char tmpl[PATH_MAX];

    if (work_dir[0] != '\0')
        return; /* reuse the dir left behind by the preceding case */
    if (base == NULL || *base == '\0')
        base = getenv("TMPDIR");
    if (base == NULL || *base == '\0')
        base = "/tmp";
    mkdir(base, 0700); /* best effort; may already exist */
    snprintf(tmpl, sizeof tmpl, "%s/benchc.XXXXXX", base);
    if (mkdtemp(tmpl) == NULL) {
        fprintf(stderr, "bench: mkdtemp(%s): %s\n", tmpl, strerror(errno));
        exit(1);
    }
    snprintf(work_dir, sizeof work_dir, "%s", tmpl);
}

static void *xmalloc(size_t n)
{
    void *p = malloc(n);

    if (p == NULL) {
        fprintf(stderr, "bench: malloc(%zu): out of memory\n", n);
        exit(1);
    }
    return p;
}

static ssize_t write_full(int fd, const void *buf, size_t n)
{
    const char *p = buf;
    size_t done = 0;

    while (done < n) {
        ssize_t w = write(fd, p + done, n - done);
        if (w < 0) {
            if (errno == EINTR)
                continue;
            return -1;
        }
        done += (size_t)w;
    }
    return (ssize_t)done;
}

static ssize_t read_full(int fd, void *buf, size_t n)
{
    char *p = buf;
    size_t done = 0;

    while (done < n) {
        ssize_t r = read(fd, p + done, n - done);
        if (r < 0) {
            if (errno == EINTR)
                continue;
            return -1;
        }
        if (r == 0)
            break;
        done += (size_t)r;
    }
    return (ssize_t)done;
}

/* -------------------------------------------------------------- int cases --- */

#define INT_ITERS 100000000ULL

static volatile uint64_t int_sink;

static uint64_t xorshift_loop(uint64_t iters, uint64_t seed)
{
    uint64_t x = seed;
    uint64_t i;

    if (x == 0)
        x = 0x9e3779b97f4a7c15ULL;
    for (i = 0; i < iters; i++) {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
    }
    return x;
}

static void case_int_single(int rep)
{
    long long t0, t1;

    t0 = now_ns();
    int_sink = xorshift_loop(INT_ITERS, 88172645463325252ULL);
    t1 = now_ns();
    emit("int_single", rep, t1 - t0);
}

struct thread_arg {
    uint64_t iters;
    uint64_t seed;
    uint64_t result;
};

static void *thread_fn(void *p)
{
    struct thread_arg *a = p;

    a->result = xorshift_loop(a->iters, a->seed);
    return NULL;
}

static void case_int_multi(int rep)
{
    long n = thread_count();
    pthread_t *tids = xmalloc(sizeof(pthread_t) * (size_t)n);
    struct thread_arg *args = xmalloc(sizeof(struct thread_arg) * (size_t)n);
    long long t0, t1;
    long i;

    for (i = 0; i < n; i++) {
        args[i].iters = INT_ITERS;
        args[i].seed = 0x9e3779b97f4a7c15ULL + (uint64_t)i * 0x2545f4914f6cdd1dULL;
        args[i].result = 0;
    }
    t0 = now_ns();
    for (i = 0; i < n; i++) {
        if (pthread_create(&tids[i], NULL, thread_fn, &args[i]) != 0) {
            fprintf(stderr, "bench: pthread_create failed\n");
            exit(1);
        }
    }
    for (i = 0; i < n; i++)
        pthread_join(tids[i], NULL);
    t1 = now_ns();
    for (i = 0; i < n; i++)
        int_sink ^= args[i].result;
    printf("# int_multi threads %ld\n", n);
    emit("int_multi", rep, t1 - t0);
    free(tids);
    free(args);
}

/* ------------------------------------------------------------ thread_mix --- */

/* Two worker threads of ONE process run concurrently, each doing a fixed
 * amount of either a pure integer loop ("cpu", no syscalls in the loop) or a
 * getpid loop ("sys"). Comparing the three mixes separates serialization in
 * pure user-mode execution from serialization at the syscall handoff:
 *   cpu_cpu - does plain guest CPU work scale across two threads?
 *   cpu_sys - is the CPU thread stalled while the other thread syscalls?
 *   sys_sys - do two syscall loops serialize with each other?
 *
 * Iteration counts are fixed per worker kind (a cpu worker always runs
 * MIX_CPU_ITERS, a sys worker always runs MIX_SYS_ITERS, whatever the mix),
 * so per-thread times stay comparable across mixes. They are calibrated from
 * earlier guest runs (int_single ~1.2-1.9 ns/iter, getpid ~4-6.4 us/call) so
 * one mix run takes roughly 1-3 s in the guest. */

#define MIX_CPU_ITERS 800000000ULL
#define MIX_SYS_ITERS 300000ULL

enum mix_kind { MIX_CPU, MIX_SYS };

struct mix_arg {
    int kind;
    uint64_t iters;
    uint64_t result;
    long long t0, t1;
};

static pthread_barrier_t mix_barrier;

static void *mix_fn(void *p)
{
    struct mix_arg *a = p;
    uint64_t acc = 0;
    uint64_t i;

    pthread_barrier_wait(&mix_barrier); /* start both workers together */
    a->t0 = now_ns();
    if (a->kind == MIX_CPU) {
        acc = xorshift_loop(a->iters, 88172645463325252ULL);
    } else {
        for (i = 0; i < a->iters; i++)
            acc += (uint64_t)getpid();
    }
    a->t1 = now_ns();
    a->result = acc;
    return NULL;
}

static void case_thread_mix(int rep)
{
    const char *mix = getenv("MIX");
    struct mix_arg args[2];
    pthread_t tids[2];
    int kinds[2];
    long long t0, t1;
    int i;

    if (mix == NULL || *mix == '\0')
        mix = "cpu_sys";
    if (strcmp(mix, "cpu_cpu") == 0) {
        kinds[0] = MIX_CPU;
        kinds[1] = MIX_CPU;
    } else if (strcmp(mix, "cpu_sys") == 0) {
        kinds[0] = MIX_CPU;
        kinds[1] = MIX_SYS;
    } else if (strcmp(mix, "sys_sys") == 0) {
        kinds[0] = MIX_SYS;
        kinds[1] = MIX_SYS;
    } else {
        fprintf(stderr, "bench: unknown MIX '%s' (valid: cpu_cpu cpu_sys sys_sys)\n",
                mix);
        exit(2);
    }
    if (pthread_barrier_init(&mix_barrier, NULL, 3) != 0) {
        fprintf(stderr, "bench: pthread_barrier_init failed\n");
        exit(1);
    }
    for (i = 0; i < 2; i++) {
        args[i].kind = kinds[i];
        args[i].iters = kinds[i] == MIX_CPU ? MIX_CPU_ITERS : MIX_SYS_ITERS;
        args[i].result = 0;
        args[i].t0 = args[i].t1 = 0;
        if (pthread_create(&tids[i], NULL, mix_fn, &args[i]) != 0) {
            fprintf(stderr, "bench: pthread_create failed\n");
            exit(1);
        }
    }
    pthread_barrier_wait(&mix_barrier);
    t0 = now_ns();
    for (i = 0; i < 2; i++)
        pthread_join(tids[i], NULL);
    t1 = now_ns();
    pthread_barrier_destroy(&mix_barrier);
    for (i = 0; i < 2; i++)
        int_sink ^= args[i].result;
    printf("# thread_mix MIX=%s cpu_iters=%llu sys_iters=%llu\n", mix,
           (unsigned long long)MIX_CPU_ITERS, (unsigned long long)MIX_SYS_ITERS);
    for (i = 0; i < 2; i++)
        printf("# thread_mix thread%d %s %lld\n", i,
               args[i].kind == MIX_CPU ? "cpu" : "sys", args[i].t1 - args[i].t0);
    emit("thread_mix", rep, t1 - t0);
}

/* ------------------------------------------------------------- memcpy_bw --- */

#define MEMCPY_SIZE (64 * MIB)
#define MEMCPY_PASSES 4

static void case_memcpy_bw(int rep)
{
    unsigned char *src = xmalloc((size_t)MEMCPY_SIZE);
    unsigned char *dst = xmalloc((size_t)MEMCPY_SIZE);
    long long t0, t1;
    int p;

    memset(src, 0xa5, (size_t)MEMCPY_SIZE);
    memset(dst, 0x5a, (size_t)MEMCPY_SIZE);
    t0 = now_ns();
    for (p = 0; p < MEMCPY_PASSES; p++)
        memcpy(dst, src, (size_t)MEMCPY_SIZE);
    t1 = now_ns();
    int_sink ^= dst[0] ^ dst[MEMCPY_SIZE - 1];
    emit("memcpy_bw", rep, t1 - t0);
    printf("# memcpy_bw bytes %lld\n", MEMCPY_SIZE * MEMCPY_PASSES);
    free(src);
    free(dst);
}

/* ------------------------------------------------------------ malloc_free --- */

static void case_malloc_free(int rep)
{
    static const size_t sizes[] = {16, 32, 64, 128, 256, 512, 1024, 4096};
    long long t0, t1;
    int i;

    t0 = now_ns();
    for (i = 0; i < 200000; i++) {
        size_t sz = sizes[i % (int)(sizeof sizes / sizeof sizes[0])];
        volatile unsigned char *p = malloc(sz);

        if (p == NULL) {
            fprintf(stderr, "bench: malloc(%zu) failed\n", sz);
            exit(1);
        }
        p[0] = (unsigned char)i;
        p[sz - 1] = (unsigned char)i;
        free((void *)p);
    }
    t1 = now_ns();
    emit("malloc_free", rep, t1 - t0);
}

/* -------------------------------------------------------------- fork_exec --- */

#define FORK_EXEC_N 200

static void case_fork_exec(int rep)
{
    long long t0, t1;
    int i, status;

    t0 = now_ns();
    for (i = 0; i < FORK_EXEC_N; i++) {
        pid_t pid = fork();

        if (pid == 0) {
            char *const argv[] = {"true", NULL};

            execv("/bin/true", argv);
            execvp("true", argv);
            _exit(127);
        }
        if (pid < 0) {
            fprintf(stderr, "bench: fork: %s\n", strerror(errno));
            exit(1);
        }
        waitpid(pid, &status, 0);
    }
    t1 = now_ns();
    emit("fork_exec", rep, t1 - t0);
}

/* --------------------------------------------------------- syscall cases --- */

#define GETPID_N 1000000
#define OPEN_CLOSE_N 50000

static volatile pid_t pid_sink;

static void case_syscall_getpid(int rep)
{
    long long t0, t1;
    int i;

    t0 = now_ns();
    for (i = 0; i < GETPID_N; i++)
        pid_sink = getpid();
    t1 = now_ns();
    emit("syscall_getpid", rep, t1 - t0);
}

static void case_syscall_open_close(int rep)
{
    char path[PATH_MAX];
    long long t0, t1;
    int i;

    work_setup();
    snprintf(path, sizeof path, "%s/scratch.bin", work_dir);
    t0 = now_ns();
    for (i = 0; i < OPEN_CLOSE_N; i++) {
        int fd = openat(AT_FDCWD, path, O_RDWR | O_CREAT, 0644);

        if (fd < 0) {
            fprintf(stderr, "bench: openat(%s): %s\n", path, strerror(errno));
            exit(1);
        }
        close(fd);
    }
    t1 = now_ns();
    work_cleanup();
    emit("syscall_open_close", rep, t1 - t0);
}

/* ----------------------------------------------------------- pipe cases --- */

#define PINGPONG_ROUNDTRIPS 100000
#define PINGPONG_MSG 64
#define STREAM_BYTES (128 * MIB)
#define STREAM_CHUNK 65536

static void case_pipe_pingpong(int rep)
{
    int a[2], b[2], status;
    pid_t pid;
    long long t0, t1;
    char msg[PINGPONG_MSG] = {0};
    char rsp[PINGPONG_MSG];
    int i;

    if (pipe(a) != 0 || pipe(b) != 0) {
        fprintf(stderr, "bench: pipe: %s\n", strerror(errno));
        exit(1);
    }
    pid = fork();
    if (pid < 0) {
        fprintf(stderr, "bench: fork: %s\n", strerror(errno));
        exit(1);
    }
    if (pid == 0) {
        char buf[PINGPONG_MSG];

        close(a[1]);
        close(b[0]);
        while (read_full(a[0], buf, sizeof buf) == (ssize_t)sizeof buf) {
            if (write_full(b[1], buf, sizeof buf) != (ssize_t)sizeof buf)
                break;
        }
        _exit(0);
    }
    close(a[0]);
    close(b[1]);
    t0 = now_ns();
    for (i = 0; i < PINGPONG_ROUNDTRIPS; i++) {
        msg[0] = (char)i;
        if (write_full(a[1], msg, sizeof msg) != (ssize_t)sizeof msg)
            break;
        if (read_full(b[0], rsp, sizeof rsp) != (ssize_t)sizeof rsp)
            break;
    }
    t1 = now_ns();
    close(a[1]);
    close(b[0]);
    waitpid(pid, &status, 0);
    emit("pipe_pingpong", rep, t1 - t0);
}

struct reader_arg {
    int fd;
    long long total;
};

static void *reader_fn(void *p)
{
    struct reader_arg *a = p;
    char buf[STREAM_CHUNK];
    ssize_t n;

    a->total = 0;
    while ((n = read(a->fd, buf, sizeof buf)) > 0)
        a->total += n;
    return NULL;
}

static void case_pipe_stream(int rep)
{
    int fds[2];
    pthread_t tid;
    struct reader_arg arg;
    char *buf = xmalloc(STREAM_CHUNK);
    long long t0, t1, left = STREAM_BYTES;

    if (pipe(fds) != 0) {
        fprintf(stderr, "bench: pipe: %s\n", strerror(errno));
        exit(1);
    }
    memset(buf, 0xc3, STREAM_CHUNK);
    arg.fd = fds[0];
    arg.total = 0;
    t0 = now_ns();
    if (pthread_create(&tid, NULL, reader_fn, &arg) != 0) {
        fprintf(stderr, "bench: pthread_create failed\n");
        exit(1);
    }
    while (left > 0) {
        size_t chunk = left < STREAM_CHUNK ? (size_t)left : STREAM_CHUNK;

        if (write_full(fds[1], buf, chunk) != (ssize_t)chunk) {
            fprintf(stderr, "bench: pipe write: %s\n", strerror(errno));
            exit(1);
        }
        left -= (long long)chunk;
    }
    close(fds[1]);
    pthread_join(tid, NULL);
    t1 = now_ns();
    close(fds[0]);
    emit("pipe_stream", rep, t1 - t0);
    printf("# pipe_stream bytes %lld\n", STREAM_BYTES);
    free(buf);
}

/* ------------------------------------------------------------ file cases --- */

#define FILE_SIZE (32 * MIB)
#define FILE_CHUNK MIB

static void fill_io_file(const char *path)
{
    char *buf = xmalloc((size_t)FILE_CHUNK);
    long long left = FILE_SIZE;
    int fd = open(path, O_CREAT | O_TRUNC | O_WRONLY, 0644);

    if (fd < 0) {
        fprintf(stderr, "bench: open(%s): %s\n", path, strerror(errno));
        exit(1);
    }
    memset(buf, 0x7e, (size_t)FILE_CHUNK);
    while (left > 0) {
        size_t chunk = left < FILE_CHUNK ? (size_t)left : FILE_CHUNK;

        if (write_full(fd, buf, chunk) != (ssize_t)chunk) {
            fprintf(stderr, "bench: write(%s): %s\n", path, strerror(errno));
            exit(1);
        }
        left -= (long long)chunk;
    }
    close(fd);
    free(buf);
}

static void case_file_write_sync(int rep)
{
    char path[PATH_MAX];
    char *buf = xmalloc((size_t)FILE_CHUNK);
    long long t0, t1;
    int fd, i;

    work_setup();
    snprintf(path, sizeof path, "%s/io.bin", work_dir);
    fd = open(path, O_CREAT | O_TRUNC | O_WRONLY, 0644);
    if (fd < 0) {
        fprintf(stderr, "bench: open(%s): %s\n", path, strerror(errno));
        exit(1);
    }
    memset(buf, 0x5b, (size_t)FILE_CHUNK);
    t0 = now_ns();
    for (i = 0; i < FILE_SIZE / FILE_CHUNK; i++) {
        if (write_full(fd, buf, (size_t)FILE_CHUNK) != FILE_CHUNK) {
            fprintf(stderr, "bench: write(%s): %s\n", path, strerror(errno));
            exit(1);
        }
    }
    fsync(fd);
    t1 = now_ns();
    close(fd);
    free(buf);
    emit("file_write_sync", rep, t1 - t0);
    /* Keep io.bin around only for the immediately following file_read in
     * the same rep; cleanup happens in file_read or at the next setup. */
}

static void case_file_read(int rep)
{
    char path[PATH_MAX];
    char *buf = xmalloc((size_t)FILE_CHUNK);
    struct stat st;
    long long t0, t1, total = 0;
    int fd;
    ssize_t n;

    work_setup();
    snprintf(path, sizeof path, "%s/io.bin", work_dir);
    if (stat(path, &st) != 0 || st.st_size != FILE_SIZE) {
        /* Standalone run: generate the file untimed first. */
        fill_io_file(path);
    }
    fd = open(path, O_RDONLY);
    if (fd < 0) {
        fprintf(stderr, "bench: open(%s): %s\n", path, strerror(errno));
        exit(1);
    }
    t0 = now_ns();
    while ((n = read(fd, buf, (size_t)FILE_CHUNK)) > 0)
        total += n;
    t1 = now_ns();
    close(fd);
    free(buf);
    work_cleanup();
    printf("# file_read bytes %lld\n", total);
    emit("file_read", rep, t1 - t0);
}

/* ------------------------------------------------------------ compress_lz --- */

#define LZ_IN_SIZE (32 * MIB)
#define LZ_HASH_BITS 16
#define LZ_HASH_SIZE (1u << LZ_HASH_BITS)
#define LZ_WINDOW 32768
#define LZ_MAX_MATCH 258
#define LZ_MAX_CHAIN 16

static volatile uint64_t lz_sink;

static unsigned lz_hash(const unsigned char *p)
{
    uint32_t v = (uint32_t)p[0] | ((uint32_t)p[1] << 8) | ((uint32_t)p[2] << 16);

    return (unsigned)((v * 2654435761u) >> (32 - LZ_HASH_BITS));
}

static void gen_lz_data(unsigned char *buf, size_t n)
{
    uint64_t x = 0x243f6a8885a308d3ULL;
    size_t i;

    for (i = 0; i < n; i++) {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        if (i >= 2048 && (i & 8191) < 4096)
            buf[i] = buf[i - 2048]; /* repeated runs -> real matches */
        else
            buf[i] = (unsigned char)x;
    }
}

/* Tiny hash-chain LZ77 compressor. The output is only counted (and folded
 * into lz_sink), never stored: match finding is the work we measure. */
static void lz_compress(const unsigned char *in, size_t n)
{
    int32_t *head = xmalloc(sizeof(int32_t) * LZ_HASH_SIZE);
    int32_t *prev = xmalloc(sizeof(int32_t) * LZ_WINDOW);
    size_t pos = 0;
    uint64_t out_bytes = 0;
    uint64_t matches = 0;

    memset(head, 0xff, sizeof(int32_t) * LZ_HASH_SIZE);
    memset(prev, 0xff, sizeof(int32_t) * LZ_WINDOW);
    while (pos + 3 < n) {
        unsigned h = lz_hash(in + pos);
        int32_t cand = head[h];
        size_t best = 0;
        int chain = 0;

        prev[pos & (LZ_WINDOW - 1)] = cand;
        head[h] = (int32_t)pos;
        while (cand >= 0 && chain < LZ_MAX_CHAIN) {
            size_t dist = pos - (size_t)cand;
            size_t maxlen, len;

            chain++;
            if (dist == 0 || dist > LZ_WINDOW)
                break;
            if (pos + best >= n)
                break; /* best already reaches the end of the input */
            if (in[cand + best] != in[pos + best]) {
                cand = prev[cand & (LZ_WINDOW - 1)];
                continue;
            }
            maxlen = n - pos;
            if (maxlen > LZ_MAX_MATCH)
                maxlen = LZ_MAX_MATCH;
            len = 0;
            while (len < maxlen && in[cand + len] == in[pos + len])
                len++;
            if (len > best)
                best = len;
            cand = prev[cand & (LZ_WINDOW - 1)];
        }
        if (best >= 3) {
            size_t k;

            out_bytes += 2; /* length/distance token */
            matches++;
            /* Keep the chain valid across the skipped span. */
            for (k = 1; k < best && pos + k + 3 < n; k++) {
                size_t p = pos + k;
                unsigned hh = lz_hash(in + p);

                prev[p & (LZ_WINDOW - 1)] = head[hh];
                head[hh] = (int32_t)p;
            }
            pos += best;
        } else {
            out_bytes++;
            pos++;
        }
    }
    out_bytes += n - pos; /* trailing literals */
    lz_sink = out_bytes ^ (matches << 32);
    free(head);
    free(prev);
}

static void case_compress_lz(int rep)
{
    unsigned char *buf = xmalloc((size_t)LZ_IN_SIZE);
    long long t0, t1;

    gen_lz_data(buf, (size_t)LZ_IN_SIZE);
    t0 = now_ns();
    lz_compress(buf, (size_t)LZ_IN_SIZE);
    t1 = now_ns();
    free(buf);
    emit("compress_lz", rep, t1 - t0);
    printf("# compress_lz bytes %lld\n", (long long)LZ_IN_SIZE);
}

/* ------------------------------------------------------------------ main --- */

struct case_def {
    const char *name;
    void (*fn)(int rep);
};

static const struct case_def cases[] = {
    {"int_single", case_int_single},
    {"int_multi", case_int_multi},
    {"thread_mix", case_thread_mix},
    {"memcpy_bw", case_memcpy_bw},
    {"malloc_free", case_malloc_free},
    {"fork_exec", case_fork_exec},
    {"syscall_getpid", case_syscall_getpid},
    {"syscall_open_close", case_syscall_open_close},
    {"pipe_pingpong", case_pipe_pingpong},
    {"pipe_stream", case_pipe_stream},
    {"file_write_sync", case_file_write_sync},
    {"file_read", case_file_read},
    {"compress_lz", case_compress_lz},
};

#define NCASES ((int)(sizeof cases / sizeof cases[0]))

/* ----------------------------------------------------------- case filter --- */

/* BENCH_CASES limits which cases `all` runs. Unset (or "all") runs the whole
 * suite; otherwise it is a comma- or space-separated list of case names.
 * Unknown names are a hard error so a typo cannot silently shrink a run.
 * The order of the table above is always preserved. */
static int case_enabled[NCASES];

static void parse_case_filter(void)
{
    const char *s = getenv("BENCH_CASES");
    char *buf, *tok, *save;
    int i, any = 0;

    for (i = 0; i < NCASES; i++)
        case_enabled[i] = 1;
    if (s == NULL || *s == '\0' || strcmp(s, "all") == 0)
        return;

    buf = xmalloc(strlen(s) + 1);
    strcpy(buf, s);
    for (i = 0; i < NCASES; i++)
        case_enabled[i] = 0;
    for (tok = strtok_r(buf, ", \t", &save); tok != NULL;
         tok = strtok_r(NULL, ", \t", &save)) {
        int idx = -1;

        if (strcmp(tok, "all") == 0) {
            for (i = 0; i < NCASES; i++)
                case_enabled[i] = 1;
            any = 1;
            continue;
        }
        for (i = 0; i < NCASES; i++)
            if (strcmp(tok, cases[i].name) == 0)
                idx = i;
        if (idx < 0) {
            fprintf(stderr, "bench: unknown case '%s' in BENCH_CASES\n", tok);
            fprintf(stderr, "valid cases:");
            for (i = 0; i < NCASES; i++)
                fprintf(stderr, " %s", cases[i].name);
            fprintf(stderr, " (or all)\n");
            exit(2);
        }
        case_enabled[idx] = 1;
        any = 1;
    }
    free(buf);
    if (!any) {
        fprintf(stderr, "bench: BENCH_CASES selects no cases\n");
        exit(2);
    }
}

static void usage(const char *argv0)
{
    int i;

    fprintf(stderr, "usage: %s [list|all|<case>]  (env: REP, THREADS, MIX, BENCH_WORK, BENCH_CASES)\n",
            argv0);
    fprintf(stderr, "cases:");
    for (i = 0; i < NCASES; i++)
        fprintf(stderr, " %s", cases[i].name);
    fprintf(stderr, "\n");
}

int main(int argc, char **argv)
{
    int reps, r, i;

    reps = (int)env_long("REP", 1);
    if (reps > 100)
        reps = 100;
    atexit(work_cleanup);
    parse_case_filter();

    if (argc < 2) {
        usage(argv[0]);
        return 2;
    }
    if (strcmp(argv[1], "list") == 0) {
        for (i = 0; i < NCASES; i++)
            printf("%s\n", cases[i].name);
        return 0;
    }
    if (strcmp(argv[1], "all") == 0) {
        for (r = 1; r <= reps; r++)
            for (i = 0; i < NCASES; i++)
                if (case_enabled[i])
                    cases[i].fn(r);
        return 0;
    }
    for (i = 0; i < NCASES; i++) {
        if (strcmp(argv[1], cases[i].name) == 0) {
            for (r = 1; r <= reps; r++)
                cases[i].fn(r);
            return 0;
        }
    }
    fprintf(stderr, "bench: unknown case '%s'\n", argv[1]);
    usage(argv[0]);
    return 2;
}
