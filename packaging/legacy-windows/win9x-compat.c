#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <tlhelp32.h>
#include <wincrypt.h>

static FARPROC lookup(const char *module_name, const char *symbol)
{
    HMODULE module = GetModuleHandleA(module_name);
    if (!module) {
        // Resolve the loader through the original kernel32 exports.
        typedef HMODULE (WINAPI *LoadFn)(LPCSTR);
        HMODULE kernel = GetModuleHandleA("kernel32.dll");
        LoadFn load = kernel ? (LoadFn)GetProcAddress(kernel, "LoadLibraryA") : NULL;
        module = load ? load(module_name) : NULL;
    }
    return module ? GetProcAddress(module, symbol) : NULL;
}

static BOOL unsupported(void)
{
    SetLastError(ERROR_CALL_NOT_IMPLEMENTED);
    return FALSE;
}

static HANDLE WINAPI compat_create_job(LPSECURITY_ATTRIBUTES security, LPCWSTR name)
{
    typedef HANDLE (WINAPI *Fn)(LPSECURITY_ATTRIBUTES, LPCWSTR);
    Fn native = (Fn)lookup("kernel32.dll", "CreateJobObjectW");
    if (native) {
        return native(security, name);
    }
    unsupported();
    return NULL;
}

static BOOL WINAPI compat_assign_job(HANDLE job, HANDLE process)
{
    typedef BOOL (WINAPI *Fn)(HANDLE, HANDLE);
    Fn native = (Fn)lookup("kernel32.dll", "AssignProcessToJobObject");
    return native ? native(job, process) : unsupported();
}

static BOOL WINAPI compat_set_job(HANDLE job, JOBOBJECTINFOCLASS kind, LPVOID input, DWORD size)
{
    typedef BOOL (WINAPI *Fn)(HANDLE, JOBOBJECTINFOCLASS, LPVOID, DWORD);
    Fn native = (Fn)lookup("kernel32.dll", "SetInformationJobObject");
    return native ? native(job, kind, input, size) : unsupported();
}

static BOOL WINAPI compat_end_job(HANDLE job, UINT code)
{
    typedef BOOL (WINAPI *Fn)(HANDLE, UINT);
    Fn native = (Fn)lookup("kernel32.dll", "TerminateJobObject");
    return native ? native(job, code) : unsupported();
}

static HANDLE WINAPI compat_snapshot(DWORD flags, DWORD pid)
{
    typedef HANDLE (WINAPI *Fn)(DWORD, DWORD);
    Fn native = (Fn)lookup("kernel32.dll", "CreateToolhelp32Snapshot");
    if (native) {
        return native(flags, pid);
    }
    unsupported();
    return INVALID_HANDLE_VALUE;
}

static BOOL process_entry(HANDLE snapshot, LPPROCESSENTRY32W output,
                          const char *wide_name, const char *ansi_name)
{
    typedef BOOL (WINAPI *WideFn)(HANDLE, LPPROCESSENTRY32W);
    typedef BOOL (WINAPI *AnsiFn)(HANDLE, LPPROCESSENTRY32);
    WideFn wide = (WideFn)lookup("kernel32.dll", wide_name);
    if (wide) {
        return wide(snapshot, output);
    }
    AnsiFn ansi = (AnsiFn)lookup("kernel32.dll", ansi_name);
    if (!ansi) {
        return unsupported();
    }
    if (!output || output->dwSize < sizeof(*output)) {
        SetLastError(ERROR_INVALID_PARAMETER);
        return FALSE;
    }
    PROCESSENTRY32 entry;
    entry.dwSize = sizeof(entry);
    if (!ansi(snapshot, &entry)) {
        return FALSE;
    }
    output->cntUsage = entry.cntUsage;
    output->th32ProcessID = entry.th32ProcessID;
    output->th32DefaultHeapID = entry.th32DefaultHeapID;
    output->th32ModuleID = entry.th32ModuleID;
    output->cntThreads = entry.cntThreads;
    output->th32ParentProcessID = entry.th32ParentProcessID;
    output->pcPriClassBase = entry.pcPriClassBase;
    output->dwFlags = entry.dwFlags;
    return MultiByteToWideChar(CP_ACP, 0, entry.szExeFile, -1,
                               output->szExeFile, MAX_PATH) > 0;
}

static BOOL WINAPI compat_process_first(HANDLE snapshot, LPPROCESSENTRY32W output)
{
    return process_entry(snapshot, output, "Process32FirstW", "Process32First");
}

static BOOL WINAPI compat_process_next(HANDLE snapshot, LPPROCESSENTRY32W output)
{
    return process_entry(snapshot, output, "Process32NextW", "Process32Next");
}

static BOOL WINAPI compat_seek(HANDLE file, LARGE_INTEGER offset, PLARGE_INTEGER result, DWORD origin)
{
    LONG high = offset.HighPart;
    SetLastError(ERROR_SUCCESS);
    DWORD low = SetFilePointer(file, offset.LowPart, &high, origin);
    if (low == INVALID_SET_FILE_POINTER && GetLastError() != ERROR_SUCCESS) {
        return FALSE;
    }
    if (result) {
        result->LowPart = low;
        result->HighPart = high;
    }
    return TRUE;
}

static BOOL WINAPI compat_critical_section(LPCRITICAL_SECTION section, DWORD spins)
{
    (void)spins;
    InitializeCriticalSection(section);
    return TRUE;
}

static BOOL WINAPI compat_is_debugger(void)
{
    return FALSE;
}

static BOOL WINAPI compat_processor_feature(DWORD feature)
{
    (void)feature;
    return FALSE;
}

static BOOLEAN WINAPI compat_secure_random(PVOID data, ULONG size)
{
    typedef BOOLEAN (WINAPI *RandomFn)(PVOID, ULONG);
    typedef BOOL (WINAPI *AcquireFn)(HCRYPTPROV *, LPCSTR, LPCSTR, DWORD, DWORD);
    typedef BOOL (WINAPI *GenerateFn)(HCRYPTPROV, DWORD, BYTE *);
    typedef BOOL (WINAPI *ReleaseFn)(HCRYPTPROV, DWORD);
    RandomFn native = (RandomFn)lookup("advapi32.dll", "SystemFunction036");
    if (native) {
        return native(data, size);
    }
    AcquireFn acquire = (AcquireFn)lookup("advapi32.dll", "CryptAcquireContextA");
    GenerateFn generate = (GenerateFn)lookup("advapi32.dll", "CryptGenRandom");
    ReleaseFn release = (ReleaseFn)lookup("advapi32.dll", "CryptReleaseContext");
    HCRYPTPROV provider;
    if (!acquire || !generate || !release ||
        !acquire(&provider, NULL, NULL, PROV_RSA_FULL, CRYPT_VERIFYCONTEXT)) {
        return FALSE;
    }
    BOOL generated = generate(provider, size, (BYTE *)data);
    release(provider, 0);
    return generated != FALSE;
}

static ULONG_PTR pointer_secret(void)
{
    static ULONG_PTR secret;
    ULONG_PTR current = __atomic_load_n(&secret, __ATOMIC_ACQUIRE);
    if (current) {
        return current;
    }
    if (!compat_secure_random(&current, sizeof(current)) || !current) {
        ExitProcess(ERROR_CALL_NOT_IMPLEMENTED);
    }
    ULONG_PTR empty = 0;
    __atomic_compare_exchange_n(&secret, &empty, current, 0,
                                __ATOMIC_ACQ_REL, __ATOMIC_ACQUIRE);
    return empty ? empty : current;
}

// The contemporary CRT's x86 cookie initializer can use SSE before main.
// Preserve its nonzero cookie and complement using the legacy system CSPRNG.
ULONG_PTR __security_cookie = 0xbb40e64fUL;
ULONG_PTR __security_cookie_complement = ~0xbb40e64fUL;

void __cdecl __security_init_cookie(void)
{
    const ULONG_PTR default_cookie = 0xbb40e64fUL;
    ULONG_PTR cookie = __security_cookie;
    if (cookie != default_cookie && (cookie & 0xffff0000UL)) {
        __security_cookie_complement = ~cookie;
        return;
    }
    if (!compat_secure_random(&cookie, sizeof(cookie))) {
        ExitProcess(ERROR_CALL_NOT_IMPLEMENTED);
    }
    if (cookie == default_cookie) {
        cookie++;
    }
    if (!(cookie & 0xffff0000UL)) {
        cookie |= (cookie | 0x4711UL) << 16;
    }
    __security_cookie = cookie;
    __security_cookie_complement = ~cookie;
}

static PVOID WINAPI compat_encode_pointer(PVOID pointer)
{
    typedef PVOID (WINAPI *Fn)(PVOID);
    Fn native = (Fn)lookup("kernel32.dll", "EncodePointer");
    return native ? native(pointer) : (PVOID)((ULONG_PTR)pointer ^ pointer_secret());
}

static PVOID WINAPI compat_decode_pointer(PVOID pointer)
{
    typedef PVOID (WINAPI *Fn)(PVOID);
    Fn native = (Fn)lookup("kernel32.dll", "DecodePointer");
    return native ? native(pointer) : (PVOID)((ULONG_PTR)pointer ^ pointer_secret());
}

static HANDLE WINAPI compat_find_file(LPCSTR pattern, FINDEX_INFO_LEVELS level,
                                      LPVOID output, FINDEX_SEARCH_OPS operation,
                                      LPVOID filter, DWORD flags)
{
    if ((level != FindExInfoStandard && level != FindExInfoBasic) ||
        operation != FindExSearchNameMatch || filter ||
        (flags & ~FIND_FIRST_EX_LARGE_FETCH)) {
        unsupported();
        return INVALID_HANDLE_VALUE;
    }
    return FindFirstFileA(pattern, (LPWIN32_FIND_DATAA)output);
}

static BOOL WINAPI compat_module_handle(DWORD flags, LPCWSTR name, HMODULE *output)
{
    typedef BOOL (WINAPI *Fn)(DWORD, LPCWSTR, HMODULE *);
    Fn native = (Fn)lookup("kernel32.dll", "GetModuleHandleExW");
    if (native) {
        return native(flags, name, output);
    }
    if (!output || ((flags & GET_MODULE_HANDLE_EX_FLAG_PIN) &&
                    (flags & GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT))) {
        SetLastError(ERROR_INVALID_PARAMETER);
        return FALSE;
    }
    *output = NULL;
    HMODULE module;
    char ansi[MAX_PATH];
    if (flags & GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS) {
        MEMORY_BASIC_INFORMATION info;
        if (!VirtualQuery(name, &info, sizeof(info))) {
            return FALSE;
        }
        module = (HMODULE)info.AllocationBase;
        if (!GetModuleFileNameA(module, ansi, sizeof(ansi))) {
            return FALSE;
        }
    } else if (name) {
        if (!WideCharToMultiByte(CP_ACP, 0, name, -1, ansi, sizeof(ansi), NULL, NULL)) {
            return FALSE;
        }
        module = GetModuleHandleA(ansi);
    } else {
        module = GetModuleHandleA(NULL);
    }
    if (!module) {
        return FALSE;
    }
    if (!(flags & GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT)) {
        DWORD length = GetModuleFileNameA(module, ansi, sizeof(ansi));
        if (!length || length >= sizeof(ansi)) {
            return FALSE;
        }
        module = LoadLibraryA(ansi);
    }
    *output = module;
    return module != NULL;
}

static void WINAPI compat_list_head(PSLIST_HEADER head)
{
    DWORD *words = (DWORD *)head;
    words[0] = 0;
    words[1] = 0;
}

#define REPLACE_IMPORT(name, bytes, function) \
    __asm__(".globl _" #name "@" #bytes "\n" \
            ".set _" #name "@" #bytes ", _" #function "@" #bytes); \
    __typeof__(&function) compat_import_##name __asm__("__imp__" #name "@" #bytes) = function

REPLACE_IMPORT(CreateJobObjectW, 8, compat_create_job);
REPLACE_IMPORT(AssignProcessToJobObject, 8, compat_assign_job);
REPLACE_IMPORT(SetInformationJobObject, 16, compat_set_job);
REPLACE_IMPORT(TerminateJobObject, 8, compat_end_job);
REPLACE_IMPORT(CreateToolhelp32Snapshot, 8, compat_snapshot);
REPLACE_IMPORT(Process32FirstW, 8, compat_process_first);
REPLACE_IMPORT(Process32NextW, 8, compat_process_next);
REPLACE_IMPORT(SetFilePointerEx, 20, compat_seek);
REPLACE_IMPORT(InitializeCriticalSectionAndSpinCount, 8, compat_critical_section);
REPLACE_IMPORT(IsDebuggerPresent, 0, compat_is_debugger);
REPLACE_IMPORT(IsProcessorFeaturePresent, 4, compat_processor_feature);
REPLACE_IMPORT(SystemFunction036, 8, compat_secure_random);
REPLACE_IMPORT(EncodePointer, 4, compat_encode_pointer);
REPLACE_IMPORT(DecodePointer, 4, compat_decode_pointer);
REPLACE_IMPORT(FindFirstFileExA, 24, compat_find_file);
REPLACE_IMPORT(GetModuleHandleExW, 12, compat_module_handle);
REPLACE_IMPORT(InitializeSListHead, 4, compat_list_head);
