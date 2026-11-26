/* victory_linux.so: the unix side of the helper. Loaded by Wine's ntdll as
 * the unix library of the builtin PE `victory_linux.dll`; reached through
 * `__wine_unix_call(handle, code, args)`. Plain Linux calls only; nothing
 * here knows about the title. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <linux/fs.h>
#include <linux/userfaultfd.h>
#include <stdio.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/statfs.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

#include "victory_linux.h"

typedef int NTSTATUS;
typedef void *HANDLE;
/* ntdll.so (DT_NEEDED, matched by soname to the loaded one). */
extern NTSTATUS wine_server_handle_to_fd(HANDLE handle, unsigned int access, int *unix_fd, unsigned int *options);

static int pagemap = -1;

static uint64_t now_ns(void)
{
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return (uint64_t)t.tv_sec * 1000000000ull + t.tv_nsec;
}

static NTSTATUS hello(void *p)
{
    struct vl_hello *a = p;
    char b[16] = {0};
    int f = open("/proc/sys/vm/unprivileged_userfaultfd", O_RDONLY | O_CLOEXEC);
    a->version = VL_VERSION;
    a->pid = getpid();
    a->unpriv_uffd = -1;
    if (f >= 0) {
        if (read(f, b, sizeof b - 1) > 0) a->unpriv_uffd = b[0] - '0';
        close(f);
    }
    a->err = 0;
    return 0;
}

static NTSTATUS handle_fd(void *p)
{
    struct vl_handle_fd *a = p;
    int fd = -1;
    unsigned int options = 0;
    char link[64];
    struct statfs sf;
    struct stat st;
    NTSTATUS s = wine_server_handle_to_fd((HANDLE)(uintptr_t)a->handle, 0, &fd, &options);
    a->fd = -1;
    if (s || fd < 0) {
        a->err = s ? s : EBADF; /* NTSTATUS when nonzero and negative */
        return 0;
    }
    a->fd = fd;
    snprintf(link, sizeof link, "/proc/self/fd/%d", fd);
    ssize_t n = readlink(link, a->path, sizeof a->path - 1);
    a->path[n > 0 ? n : 0] = 0;
    a->fs_magic = fstatfs(fd, &sf) ? 0 : (uint64_t)sf.f_type;
    a->size = fstat(fd, &st) ? 0 : (uint64_t)st.st_size;
    a->err = 0;
    return 0;
}

static NTSTATUS map(void *p)
{
    struct vl_map *a = p;
    int prot = a->prot ? (int)a->prot : PROT_READ | PROT_WRITE;
    void *r = mmap((void *)(uintptr_t)a->addr, a->len, prot, MAP_SHARED | MAP_FIXED, (int)a->fd, (off_t)a->offset);
    a->err = r == MAP_FAILED ? errno : (r != (void *)(uintptr_t)a->addr ? EFAULT : 0);
    return 0;
}

/* What Wine leaves in a reserved range: anonymous, inaccessible, no swap. */
static NTSTATUS reserve(void *p)
{
    struct vl_map *a = p;
    void *r = mmap((void *)(uintptr_t)a->addr, a->len, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED | MAP_NORESERVE, -1, 0);
    a->err = r == MAP_FAILED ? errno : 0;
    return 0;
}

static NTSTATUS uffd_open(void *p)
{
    struct vl_uffd_open *a = p;
    struct uffdio_api api = {.api = UFFD_API,
                             .features = UFFD_FEATURE_WP_ASYNC | UFFD_FEATURE_WP_HUGETLBFS_SHMEM | UFFD_FEATURE_WP_UNPOPULATED};
    /* User-mode-only works without privilege (vm.unprivileged_userfaultfd=0);
     * async write-protect resolves faults in the kernel, so kernel-side
     * writes are tracked too. */
    int fd = syscall(SYS_userfaultfd, O_CLOEXEC | O_NONBLOCK | UFFD_USER_MODE_ONLY);
    a->fd = -1;
    if (fd < 0) {
        a->err = errno;
        return 0;
    }
    if (ioctl(fd, UFFDIO_API, &api)) {
        a->err = errno;
        close(fd);
        return 0;
    }
    a->fd = fd;
    a->features = api.features;
    a->err = 0;
    return 0;
}

static NTSTATUS uffd_wp(void *p)
{
    struct vl_uffd_wp *a = p;
    if (a->do_register) {
        struct uffdio_register r = {.range = {a->addr, a->len}, .mode = UFFDIO_REGISTER_MODE_WP};
        if (ioctl((int)a->uffd, UFFDIO_REGISTER, &r)) {
            a->err = errno;
            return 0;
        }
    }
    struct uffdio_writeprotect w = {.range = {a->addr, a->len}, .mode = UFFDIO_WRITEPROTECT_MODE_WP};
    a->err = ioctl((int)a->uffd, UFFDIO_WRITEPROTECT, &w) ? errno : 0;
    return 0;
}

static NTSTATUS scan(void *p)
{
    struct vl_scan *a = p;
    uint64_t cur = a->start, t = now_ns();
    a->regions = a->pages = 0;
    a->err = 0;
    if (pagemap < 0) pagemap = open("/proc/self/pagemap", O_RDONLY | O_CLOEXEC);
    if (pagemap < 0) {
        a->err = errno;
        return 0;
    }
    while (cur < a->end && a->regions < a->vec_len) {
        struct page_region *v = (struct page_region *)(uintptr_t)a->vec + a->regions;
        struct pm_scan_arg s = {.size = sizeof s,
                                .flags = (a->protect ? PM_SCAN_WP_MATCHING : 0) | PM_SCAN_CHECK_WPASYNC,
                                .start = cur, .end = a->end,
                                .vec = (uint64_t)(uintptr_t)v, .vec_len = a->vec_len - a->regions,
                                .category_mask = PAGE_IS_WRITTEN, .return_mask = PAGE_IS_WRITTEN};
        long r = ioctl(pagemap, PAGEMAP_SCAN, &s);
        if (r < 0) {
            a->err = errno;
            break;
        }
        for (long i = 0; i < r; i++) a->pages += (v[i].end - v[i].start) >> 12;
        a->regions += r;
        cur = s.walk_end;
        if (r == 0) break;
    }
    a->walk_end = cur;
    a->ns = now_ns() - t;
    return 0;
}

static NTSTATUS maps_at(void *p)
{
    struct vl_maps_at *a = p;
    char l[512];
    FILE *f = fopen("/proc/self/maps", "re");
    a->line[0] = 0;
    a->err = ENOENT;
    if (!f) {
        a->err = errno;
        return 0;
    }
    while (fgets(l, sizeof l, f)) {
        unsigned long s, e;
        if (sscanf(l, "%lx-%lx", &s, &e) == 2 && a->addr >= s && a->addr < e) {
            l[strcspn(l, "\n")] = 0;
            snprintf(a->line, sizeof a->line, "%s", l);
            a->err = 0;
            break;
        }
    }
    fclose(f);
    return 0;
}

static NTSTATUS bench_map(void *p)
{
    struct vl_bench_map *a = p;
    a->ns_total = a->ns_max = 0;
    a->err = 0;
    for (uint64_t i = 0; i < a->n; i++) {
        uint64_t off = a->offset0 + (i * a->stride) % (a->span ? a->span : 1);
        uint64_t t = now_ns();
        void *at = (void *)(uintptr_t)(a->addr + i * a->len);
        void *r = mmap(at, a->len, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_FIXED, (int)a->fd, (off_t)off);
        uint64_t d = now_ns() - t;
        if (r != at) {
            a->err = errno ? errno : EFAULT;
            return 0;
        }
        a->ns_total += d;
        if (d > a->ns_max) a->ns_max = d;
    }
    return 0;
}

static NTSTATUS close_fd(void *p)
{
    struct vl_close *a = p;
    a->err = close((int)a->fd) ? errno : 0;
    return 0;
}

/* Protection of pages this library mapped (Wine refuses VirtualProtect on
 * them: it still sees its placeholder there). */
static NTSTATUS protect(void *p)
{
    struct vl_map *a = p;
    a->err = mprotect((void *)(uintptr_t)a->addr, a->len, (int)a->prot) ? errno : 0;
    return 0;
}

typedef NTSTATUS (*unixlib_entry_t)(void *);
__attribute__((visibility("default"))) const unixlib_entry_t __wine_unix_call_funcs[] = {
    hello, handle_fd, map, reserve, uffd_open, uffd_wp, scan, maps_at, bench_map, close_fd, protect,
};
_Static_assert(sizeof(__wine_unix_call_funcs) / sizeof(__wine_unix_call_funcs[0]) == VL_COUNT, "table");
