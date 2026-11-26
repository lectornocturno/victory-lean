/* probe.exe: standalone proof of the native helper under Wine, outside the
 * title. Makes a section the way xmem.rs does (pagefile-backed, SEC_COMMIT,
 * placeholders + MapViewOfFile3) and tries, through victory_linux.dll/.so:
 *   (a) mmap(MAP_FIXED|MAP_SHARED) of the section's fd inside a placeholder;
 *   (b) userfaultfd async write-protect + PAGEMAP_SCAN on such mappings;
 *   (c) what Wine does around them (VirtualQuery / VirtualFree / remap).
 * Usage: probe.exe [wine_views_before_timing] */
#define _WIN32_WINNT 0x0A00
#include <windows.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include "victory_linux.h"

#ifndef MEM_RESERVE_PLACEHOLDER
#define MEM_RESERVE_PLACEHOLDER 0x00040000
#define MEM_REPLACE_PLACEHOLDER 0x00004000
#define MEM_PRESERVE_PLACEHOLDER 0x00000002
#endif
typedef PVOID(WINAPI *VA2)(HANDLE, PVOID, SIZE_T, ULONG, ULONG, void *, ULONG);
typedef PVOID(WINAPI *MV3)(HANDLE, HANDLE, PVOID, ULONG64, SIZE_T, ULONG, ULONG, void *, ULONG);
typedef BOOL(WINAPI *UV2)(HANDLE, PVOID, ULONG);
typedef LONG(WINAPI *CALL)(unsigned, void *);
static VA2 pVA2;
static MV3 pMV3;
static UV2 pUV2;
static CALL vl;
#define PG 65536ULL
#define SECPAGES 16384ULL /* 1 GiB section */
#define SLOTS 70000ULL    /* placeholder range in 64 KiB slots */
static double qf;
static double now(void) { LARGE_INTEGER t; QueryPerformanceCounter(&t); return t.QuadPart * 1e6 / qf; }
static unsigned rs = 12345;
static unsigned rnd(void) { rs = rs * 1103515245u + 12345u; return rs >> 8; }
static int cmpd(const void *a, const void *b) { double x = *(double *)a, y = *(double *)b; return x < y ? -1 : x > y; }
static void stats(const char *n, int k, double *v) {
    qsort(v, k, sizeof *v, cmpd);
    printf("  %-40s median %8.2f us  p95 %8.2f  max %8.1f\n", n, v[k / 2], v[k * 95 / 100], v[k - 1]);
}
static HANDLE sec;
static char *base, *ctl;
static int secfd;

static void query(const char *tag, void *a) {
    MEMORY_BASIC_INFORMATION m;
    struct vl_maps_at q = {.addr = (UINT64)(UINT_PTR)a};
    SIZE_T r = VirtualQuery(a, &m, sizeof m);
    vl(VL_MAPS_AT, &q);
    printf("  [%s] VirtualQuery ret %zu: alloc %p base %p size %#zx state %#lx type %#lx protect %#lx\n", tag, (size_t)r,
           m.AllocationBase, m.BaseAddress, (size_t)m.RegionSize, m.State, m.Type, m.Protect);
    /* the maps line carries the address; print only its permissions and backing */
    const char *sp = strchr(q.line, ' ');
    printf("  [%s] unix mapping: %s\n", tag, q.err ? "(none)" : (sp ? sp + 1 : q.line));
}
static int unix_rw(void *a) {
    struct vl_maps_at q = {.addr = (UINT64)(UINT_PTR)a};
    vl(VL_MAPS_AT, &q);
    return !q.err && strstr(q.line, "rw") != NULL;
}
static int wine_map(UINT64 slot, UINT64 page) {
    char *a = base + slot * PG;
    VirtualFree(a, PG, MEM_RELEASE | MEM_PRESERVE_PLACEHOLDER);
    return pMV3(sec, GetCurrentProcess(), a, page * PG, PG, MEM_REPLACE_PLACEHOLDER, PAGE_READWRITE, NULL, 0) == a;
}
static LONG native_map(UINT64 slot, UINT64 page, UINT64 n) {
    struct vl_map m = {.addr = (UINT64)(UINT_PTR)(base + slot * PG), .len = n * PG, .offset = page * PG, .fd = secfd};
    LONG s = vl(VL_MAP, &m);
    return s ? s : (LONG)m.err;
}
static UINT64 scan(char *s, char *e, int protect, struct vl_region *v, UINT64 vn, UINT64 *regions, double *us) {
    struct vl_scan a = {.start = (UINT64)(UINT_PTR)s, .end = (UINT64)(UINT_PTR)e, .protect = protect, .vec = (UINT64)(UINT_PTR)v, .vec_len = vn};
    double t = now();
    LONG st = vl(VL_SCAN, &a);
    if (us) *us = now() - t;
    if (st || a.err) { printf("  scan failed: status %#lx errno %lld\n", st, (long long)a.err); return ~0ull; }
    if (regions) *regions = a.regions;
    return a.pages;
}

int main(int argc, char **argv) {
    LARGE_INTEGER f;
    QueryPerformanceFrequency(&f);
    qf = (double)f.QuadPart;
    int wine_views = argc > 1 ? atoi(argv[1]) : 0;
    HMODULE kb = LoadLibraryA("kernelbase.dll");
    pVA2 = (VA2)GetProcAddress(kb, "VirtualAlloc2");
    pMV3 = (MV3)GetProcAddress(kb, "MapViewOfFile3");
    pUV2 = (UV2)GetProcAddress(kb, "UnmapViewOfFile2");

    /* 0. load */
    double t = now();
    HMODULE h = LoadLibraryA(getenv("PROBE_DLL") ? getenv("PROBE_DLL") : "victory_linux.dll");
    printf("load victory_linux.dll: %s (err %lu, %.0f us)\n", h ? "ok" : "FAILED", h ? 0 : GetLastError(), now() - t);
    if (!h) return 1;
    LONG(WINAPI * open)(void) = (void *)GetProcAddress(h, "vl_open");
    vl = (CALL)(void *)GetProcAddress(h, "vl_call");
    t = now();
    LONG os = open();
    printf("unix library: %s (status %#lx, %.0f us)\n", os ? "FAILED" : "ok", os, now() - t);
    if (os) return 1;
    struct vl_hello hi = {0};
    vl(VL_HELLO, &hi);
    printf("hello: version %llu, vm.unprivileged_userfaultfd=%lld\n", (unsigned long long)hi.version, (long long)hi.unpriv_uffd);
    double T[2000];
    for (int k = 0; k < 2000; k++) { double s = now(); vl(VL_HELLO, &hi); T[k] = now() - s; }
    stats("PE->unix call round trip", 2000, T);

    /* 1. the section as xmem.rs makes it under Wine */
    sec = CreateFileMappingW(INVALID_HANDLE_VALUE, NULL, PAGE_READWRITE | SEC_COMMIT, (DWORD)((SECPAGES * PG) >> 32), (DWORD)(SECPAGES * PG), NULL);
    struct vl_handle_fd hf = {.handle = (UINT64)(UINT_PTR)sec};
    vl(VL_HANDLE_FD, &hf);
    printf("section fd: %lld (err %#llx) fs magic %#llx size %llu MiB backing %s\n", (long long)hf.fd, (unsigned long long)hf.err,
           (unsigned long long)hf.fs_magic, (unsigned long long)hf.size >> 20, hf.path);
    if (hf.fd < 0) return 1;
    secfd = (int)hf.fd;
    ctl = MapViewOfFile(sec, FILE_MAP_WRITE, 0, 0, 0); /* whole-section control view (Wine's) */
    base = pVA2(GetCurrentProcess(), NULL, SLOTS * PG, MEM_RESERVE | MEM_RESERVE_PLACEHOLDER, PAGE_NOACCESS, NULL, 0);
    printf("placeholder %llu MiB: %s; control view %s\n", (SLOTS * PG) >> 20, base ? "ok" : "FAILED", ctl ? "ok" : "FAILED");
    if (!base || !ctl) return 1;

    /* 2. (a) native remap inside the placeholder, coherence both ways */
    wine_map(0, 5);
    LONG e = native_map(1, 7, 1);
    printf("(a) native mmap(MAP_FIXED|MAP_SHARED) in placeholder: %s (errno %ld)\n", e ? "FAILED" : "ok", e);
    if (e) return 1;
    strcpy(ctl + 7 * PG + 100, "via-control");
    printf("    write control -> read native: %s\n", strcmp(base + PG + 100, "via-control") ? "MISMATCH" : "ok");
    strcpy(base + PG + 200, "via-native");
    printf("    write native -> read control: %s\n", strcmp(ctl + 7 * PG + 200, "via-native") ? "MISMATCH" : "ok");
    e = native_map(0, 7, 1); /* over a view Wine mapped */
    printf("    native over a Wine view: %s, reads %s\n", e ? "FAILED" : "ok", !e && !strcmp(base + 100, "via-control") ? "ok" : "MISMATCH");
    query("native slot", base + PG);

    /* 3. cost: native remaps vs Wine remaps, with `wine_views` Wine views live */
    for (int i = 0; i < wine_views; i++) wine_map(1000 + i, rnd() % SECPAGES);
    printf("cost with %d extra Wine views live:\n", wine_views);
    for (int k = 0; k < 2000; k++) {
        UINT64 slot = 100 + rnd() % 800;
        double s = now();
        if (native_map(slot, rnd() % SECPAGES, 1)) { printf("remap failed\n"); return 1; }
        T[k] = now() - s;
    }
    stats("native remap via vl_call (incl. transition)", 2000, T);
    struct vl_bench_map b = {.addr = (UINT64)(UINT_PTR)(base + 100 * PG), .len = PG, .n = 800, .offset0 = 0, .stride = 7919 * PG, .span = SECPAGES * PG, .fd = secfd};
    vl(VL_BENCH_MAP, &b);
    printf("  native remap timed on unix side: mean %.2f us max %.1f us (err %lld)\n", b.ns_total / 800 / 1e3, b.ns_max / 1e3, (long long)b.err);
    for (int i = 0; i < 800; i++) { struct vl_map r = {.addr = (UINT64)(UINT_PTR)(base + (100 + i) * PG), .len = PG}; vl(VL_RESERVE, &r); }
    for (int k = 0; k < 500; k++) {
        UINT64 slot = 100 + k;
        double s = now();
        if (!wine_map(slot, rnd() % SECPAGES)) { printf("wine map failed %lu\n", GetLastError()); return 1; }
        T[k] = now() - s;
    }
    stats("Wine split+MapViewOfFile3", 500, T);
    for (int k = 0; k < 500; k++) {
        double s = now();
        pUV2(GetCurrentProcess(), base + (100 + k) * PG, MEM_PRESERVE_PLACEHOLDER);
        T[k] = now() - s;
    }
    stats("Wine UnmapViewOfFile2", 500, T);

    /* 4. (b) userfaultfd async write-protect + PAGEMAP_SCAN */
    struct vl_uffd_open u = {0};
    vl(VL_UFFD_OPEN, &u);
    printf("(b) userfaultfd: %s (errno %lld) features %#llx\n", u.fd < 0 ? "FAILED" : "ok", (long long)u.err, (unsigned long long)u.features);
    if (u.fd < 0) return 1;
    static struct vl_region v[1 << 16];
    /* one 64-page native mapping (contiguous file range) + slot 1 (single) + slot 0 */
    e = native_map(2000, 1000, 64);
    char *R = base + 2000 * PG, *Re = R + 64 * PG;
    for (UINT64 o = 0; o < 64 * PG; o += 4096) R[o] = 1; /* populated */
    struct vl_uffd_wp w = {.uffd = u.fd, .addr = (UINT64)(UINT_PTR)R, .len = 64 * PG, .do_register = 1};
    vl(VL_UFFD_WP, &w);
    printf("    register+WP 4 MiB native mapping: %s (errno %lld)\n", w.err ? "FAILED" : "ok", (long long)w.err);
    UINT64 regs, n = scan(R, Re, 1, v, 1 << 16, &regs, NULL);
    printf("    scan after register: %llu written pages\n", (unsigned long long)n);
    int exact = 1;
    for (int fr = 0; fr < 10; fr++) {
        int want[1024] = {0};
        for (int j = 0; j < 20; j++) { int p = rnd() % 1024; want[p] = 1; R[p * 4096 + 8] = (char)fr; }
        double us;
        n = scan(R, Re, 1, v, 1 << 16, &regs, &us);
        int got[1024] = {0};
        for (UINT64 i = 0; i < regs; i++) for (UINT64 a = v[i].start; a < v[i].end; a += 4096) got[(a - (UINT64)(UINT_PTR)R) / 4096] = 1;
        if (memcmp(want, got, sizeof want)) exact = 0;
        T[fr] = us;
        if (scan(R, Re, 1, v, 1 << 16, NULL, NULL) != 0) exact = 0;
    }
    printf("    written set exact over 10 rounds: %s\n", exact ? "yes" : "NO");
    stats("scan+reprotect 1024 pages, 20 written (vl_call)", 10, T);
    /* a write through another mapping of the same page (the control view) */
    ctl[1000 * PG + 5 * 4096] = 9;
    n = scan(R, Re, 1, v, 1 << 16, NULL, NULL);
    printf("    write through another view of the page: seen %s (%llu pages)\n", n ? "yes" : "no", (unsigned long long)n);
    /* a kernel-side write: ReadFile into a protected page */
    {
        char tmp[MAX_PATH]; GetTempPathA(MAX_PATH, tmp); strcat(tmp, "vlprobe.bin");
        HANDLE fh = CreateFileA(tmp, GENERIC_READ | GENERIC_WRITE, 0, NULL, CREATE_ALWAYS, FILE_FLAG_DELETE_ON_CLOSE, NULL);
        DWORD x; char buf[8192]; memset(buf, 7, sizeof buf);
        WriteFile(fh, buf, sizeof buf, &x, NULL); SetFilePointer(fh, 0, NULL, FILE_BEGIN);
        BOOL ok = ReadFile(fh, R + 9 * 4096, 8192, &x, NULL);
        n = scan(R, Re, 1, v, 1 << 16, &regs, NULL);
        printf("    ReadFile into protected pages: %s (%lu bytes), scan sees %llu pages (want 2)\n", ok ? "ok" : "FAILED", x, (unsigned long long)n);
        CloseHandle(fh);
    }
    /* a Wine-made view (MapViewOfFile3) registered the same way */
    wine_map(3000, 77);
    char *W = base + 3000 * PG;
    W[0] = 1;
    w = (struct vl_uffd_wp){.uffd = u.fd, .addr = (UINT64)(UINT_PTR)W, .len = PG, .do_register = 1};
    vl(VL_UFFD_WP, &w);
    scan(W, W + PG, 1, v, 16, NULL, NULL);
    W[3 * 4096] = 2;
    n = scan(W, W + PG, 1, v, 16, NULL, NULL);
    printf("    Wine's own view, register+WP: %s, write seen: %llu page(s)\n", w.err ? "FAILED" : "ok", (unsigned long long)n);
    /* cost: re-register one page after a remap; scan over many single-page mappings */
    for (int k = 0; k < 1000; k++) {
        native_map(4000 + k, rnd() % SECPAGES, 1);
        double s = now();
        w = (struct vl_uffd_wp){.uffd = u.fd, .addr = (UINT64)(UINT_PTR)(base + (4000 + k) * PG), .len = PG, .do_register = 1};
        vl(VL_UFFD_WP, &w);
        T[k] = now() - s;
        if (w.err) { printf("    re-register failed errno %lld\n", (long long)w.err); break; }
    }
    stats("register+WP one remapped page (vl_call)", 1000, T);
    for (int k = 0; k < 1000; k++) base[(4000 + k) * PG] = 1;
    double us;
    n = scan(base + 4000 * PG, base + 5000 * PG, 1, v, 1 << 16, &regs, &us);
    printf("    scan 1000 single-page mappings, all written: %llu pages in %.0f us; again (none written): ", (unsigned long long)n, us);
    n = scan(base + 4000 * PG, base + 5000 * PG, 1, v, 1 << 16, &regs, &us);
    printf("%llu pages in %.0f us\n", (unsigned long long)n, us);

    /* 5. (c) Wine around foreign mappings */
    printf("(c) Wine and foreign mappings:\n");
    query("native, registered", R);
    DWORD old;
    BOOL pr = VirtualProtect(R, PG, PAGE_READONLY, &old);
    printf("  VirtualProtect(READONLY) on native slot: %s (err %lu)\n", pr ? "ok" : "refused", pr ? 0 : GetLastError());
    /* a Wine split elsewhere in the same placeholder piece */
    native_map(50, 11, 1);
    strcpy(base + 50 * PG, "slot50");
    BOOL sp2 = VirtualFree(base + 60 * PG, PG, MEM_RELEASE | MEM_PRESERVE_PLACEHOLDER);
    query("native slot 50 after a split at slot 60", base + 50 * PG);
    printf("  split elsewhere: %s; slot 50 %s\n", sp2 ? "ok" : "refused", unix_rw(base + 50 * PG) && !strcmp(base + 50 * PG, "slot50") ? "intact" : "LOST");
    /* a Wine split of the placeholder exactly around a native mapping */
    BOOL sp = VirtualFree(base + 1 * PG, PG, MEM_RELEASE | MEM_PRESERVE_PLACEHOLDER);
    query("native slot after split around it", base + PG);
    printf("  split around native slot: %s; slot %s\n", sp ? "ok" : "refused", unix_rw(base + PG) && !strcmp(base + PG + 100, "via-control") ? "intact" : "LOST");
    /* Wine maps its own view over a native one */
    int wm = pMV3(sec, GetCurrentProcess(), base + PG, 9 * PG, PG, MEM_REPLACE_PLACEHOLDER, PAGE_READWRITE, NULL, 0) == base + PG;
    ctl[9 * PG] = 42;
    printf("  MapViewOfFile3 over the native slot: %s, shows Wine's page: %s\n", wm ? "ok" : "FAILED", unix_rw(base + PG) && base[PG] == 42 ? "yes" : "no");
    /* release the whole reservation with native mappings still inside */
    for (UINT64 s = 0; s < SLOTS; s++) pUV2(GetCurrentProcess(), base + s * PG, MEM_PRESERVE_PLACEHOLDER);
    BOOL fr = VirtualFree(base, 0, MEM_RELEASE);
    printf("  VirtualFree(MEM_RELEASE) of the placeholder range (first piece): %s (err %lu)\n", fr ? "ok" : "refused", fr ? 0 : GetLastError());
    query("freed, was native", R);
    /* the pieces: Wine split it into many placeholders; release them all */
    int pieces = 0;
    for (char *p = base; p < base + SLOTS * PG;) {
        MEMORY_BASIC_INFORMATION m;
        if (!VirtualQuery(p, &m, sizeof m)) break;
        if (m.State != MEM_FREE) { VirtualFree(m.BaseAddress, 0, MEM_RELEASE); pieces++; }
        p = (char *)m.BaseAddress + m.RegionSize;
    }
    printf("  released %d more pieces\n", pieces);
    query("all freed, was native", R);
    void *again = VirtualAlloc(R, PG, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE);
    printf("  VirtualAlloc at the old native address: %s, zero: %s\n", again == R ? "ok" : "elsewhere/failed",
           again == R && unix_rw(R) && R[0] == 0 && R[5 * 4096] == 0 ? "yes" : "no");
    if (again == R) query("re-allocated", R);
    printf("done\n");
    return 0;
}
