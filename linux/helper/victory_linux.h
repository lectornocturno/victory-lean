/* victory_linux: calls of the native helper (Wine unix library), shared by
 * the unix side, the C probe and the Rust mirror in victory-hle
 * (`linux_helper.rs`). Every call takes one of these structs; `err` is the
 * unix errno (0 = done). Layout is plain 64-bit fields so both sides agree. */
#ifndef VICTORY_LINUX_H
#define VICTORY_LINUX_H
#include <stdint.h>

#define VL_VERSION 2

enum vl_call {
    VL_HELLO = 0,     /* struct vl_hello */
    VL_HANDLE_FD,     /* struct vl_handle_fd: unix fd behind a Win32 handle */
    VL_MAP,           /* struct vl_map: mmap(MAP_FIXED|MAP_SHARED) of fd */
    VL_RESERVE,       /* struct vl_map: back to an inaccessible reservation */
    VL_UFFD_OPEN,     /* struct vl_uffd_open: userfaultfd, async write-protect */
    VL_UFFD_WP,       /* struct vl_uffd_wp: register (optional) + write-protect */
    VL_SCAN,          /* struct vl_scan: PAGEMAP_SCAN written pages, re-protect */
    VL_MAPS_AT,       /* struct vl_maps_at: the /proc/self/maps line at addr */
    VL_BENCH_MAP,     /* struct vl_bench_map: n remaps timed on the unix side */
    VL_CLOSE,         /* struct vl_close: close a unix fd from VL_HANDLE_FD / VL_UFFD_OPEN */
    VL_PROTECT,       /* struct vl_map: mprotect(addr, len, prot); prot 0 = PROT_NONE here */
    VL_COUNT
};

struct vl_hello {
    uint64_t version;  /* out */
    uint64_t pid;      /* out */
    int64_t unpriv_uffd; /* out: /proc/sys/vm/unprivileged_userfaultfd, -1 unknown */
    int64_t err;
};

struct vl_handle_fd {
    uint64_t handle;   /* in: Win32 handle (section) */
    int64_t fd;        /* out: dup'd unix fd, owned by the caller */
    uint64_t fs_magic; /* out: fstatfs f_type */
    uint64_t size;     /* out: st_size */
    char path[192];    /* out: /proc/self/fd link */
    int64_t err;
};

struct vl_map {
    uint64_t addr, len, offset; /* in */
    int64_t fd;                 /* in (VL_MAP) */
    int64_t prot;               /* in: PROT_* (VL_MAP: 0 = read/write; VL_PROTECT: as given) */
    int64_t err;
};

struct vl_uffd_open {
    int64_t fd;        /* out */
    uint64_t features; /* out: what the kernel offers */
    int64_t err;
};

struct vl_uffd_wp {
    int64_t uffd;
    uint64_t addr, len;
    int64_t do_register; /* 1: UFFDIO_REGISTER(WP) first */
    int64_t err;
};

struct vl_region { uint64_t start, end, categories; };

struct vl_scan {
    uint64_t start, end;  /* in */
    uint64_t protect;     /* in: 1 = write-protect what is returned again */
    uint64_t vec;         /* in: struct vl_region[vec_len] */
    uint64_t vec_len;     /* in */
    uint64_t regions;     /* out */
    uint64_t pages;       /* out: written 4 KiB pages */
    uint64_t walk_end;    /* out */
    uint64_t ns;          /* out: time spent in the ioctls */
    int64_t err;
};

struct vl_maps_at {
    uint64_t addr;
    char line[256];
    int64_t err;
};

struct vl_bench_map {
    uint64_t addr;      /* in: first of n slots of len bytes */
    uint64_t len, n;    /* in */
    uint64_t offset0, stride, span; /* in: file offset = offset0 + (i*stride % span) */
    int64_t fd;
    uint64_t ns_total;  /* out */
    uint64_t ns_max;    /* out */
    int64_t err;
};

struct vl_close {
    int64_t fd;
    int64_t err;
};

#endif
