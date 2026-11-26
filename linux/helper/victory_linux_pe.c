/* victory_linux.dll: the PE side of the helper, marked as a Wine builtin so
 * ntdll pairs it with victory_linux.so. One export: vl_call(code, args). */
#include <windows.h>
#include <winternl.h>

typedef UINT64 unixlib_handle_t;
typedef NTSTATUS (WINAPI *unix_call_t)(unixlib_handle_t, unsigned int, void *);
typedef NTSTATUS (WINAPI *query_t)(HANDLE, const void *, int, void *, SIZE_T, SIZE_T *);

static unixlib_handle_t handle;
static unix_call_t unix_call;
static HINSTANCE self;

BOOL WINAPI DllMain(HINSTANCE instance, DWORD reason, void *reserved)
{
    (void)reserved;
    if (reason == DLL_PROCESS_ATTACH) self = instance;
    return TRUE;
}

/* 0 = unix library ready; else the NTSTATUS of the failing step. */
__declspec(dllexport) LONG WINAPI vl_open(void)
{
    if (unix_call) return 0;
    HMODULE ntdll = GetModuleHandleA("ntdll.dll");
    query_t query = (query_t)(void *)GetProcAddress(ntdll, "NtQueryVirtualMemory");
    unix_call_t call = (unix_call_t)(void *)GetProcAddress(ntdll, "__wine_unix_call");
    if (!query || !call) return (LONG)0xC0000139; /* STATUS_ENTRYPOINT_NOT_FOUND */
    /* MemoryWineUnixFuncs */
    NTSTATUS s = query(GetCurrentProcess(), self, 1000, &handle, sizeof handle, NULL);
    if (s) return s;
    unix_call = call;
    return 0;
}

__declspec(dllexport) LONG WINAPI vl_call(unsigned int code, void *args)
{
    if (!unix_call && vl_open()) return (LONG)0xC0000135; /* STATUS_DLL_NOT_FOUND */
    return unix_call(handle, code, args);
}
