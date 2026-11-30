#define _WIN32_WINNT 0x0A00
#define COBJMACROS
#define UNICODE
#define _UNICODE
#include <windows.h>
#include <imm.h>
#include <msctf.h>
#include <ctfutb.h>
#include <stdio.h>
#include <wchar.h>

static const GUID tip_clsid = {0x8f5c2a10,0x3e77,0x4b9c,{0xa1,0xd4,0x9e,0x0b,0x7c,0x2f,0x5a,0x88}};
typedef HRESULT (WINAPI *GetClass)(REFCLSID, REFIID, void **);
typedef DWORD (WINAPI *ComponentTest)(void *);
static LONG add_calls, remove_calls, mgr_refs, lang_refs, key_refs;
static BOOL expose_managers, accept_item;
static ITfLangBarItem *stored_item;
static ITfLangBarItemMgr reject_manager;
static ITfKeystrokeMgr key_manager;
static ITfThreadMgr mgr;

static HRESULT any_query(REFIID iid, void **out) {
    *out=NULL;
    if(IsEqualIID(iid,&IID_IUnknown) || IsEqualIID(iid,&IID_ITfThreadMgr)) {
        *out=&mgr; ++mgr_refs;
    } else if(expose_managers && IsEqualIID(iid,&IID_ITfLangBarItemMgr)) {
        *out=&reject_manager; ++lang_refs;
    } else if(expose_managers && IsEqualIID(iid,&IID_ITfKeystrokeMgr)) {
        *out=&key_manager; ++key_refs;
    }
    return *out ? S_OK : E_NOINTERFACE;
}
#define IUNKNOWN_METHODS(type,name,refs) \
static HRESULT STDMETHODCALLTYPE name##_query(type *s, REFIID i, void **p) { (void)s; return any_query(i,p); } \
static ULONG STDMETHODCALLTYPE name##_add(type *s) { (void)s; return ++refs; } \
static ULONG STDMETHODCALLTYPE name##_release(type *s) { (void)s; return --refs; }
IUNKNOWN_METHODS(ITfThreadMgr,tm,mgr_refs)
IUNKNOWN_METHODS(ITfLangBarItemMgr,lb,lang_refs)
IUNKNOWN_METHODS(ITfKeystrokeMgr,km,key_refs)
static HRESULT STDMETHODCALLTYPE add_item(ITfLangBarItemMgr *s, ITfLangBarItem *item) {
    (void)s; ++add_calls;
    if (!accept_item || stored_item) return E_ACCESSDENIED;
    ITfLangBarItem_AddRef(item); stored_item=item; return S_OK;
}
static HRESULT STDMETHODCALLTYPE remove_item(ITfLangBarItemMgr *s, ITfLangBarItem *item) {
    (void)s; if(!stored_item || stored_item!=item) return E_INVALIDARG;
    ++remove_calls; stored_item=NULL; ITfLangBarItem_Release(item); return S_OK;
}
static HRESULT STDMETHODCALLTYPE no_focus(ITfThreadMgr *s, ITfDocumentMgr **p) {
    (void)s; *p=NULL; return E_FAIL;
}
static HRESULT STDMETHODCALLTYPE unadvise_key(ITfKeystrokeMgr *s, TfClientId id) {
    (void)s; (void)id; return E_FAIL;
}
static ITfLangBarItemMgrVtbl lb_table={.QueryInterface=lb_query,.AddRef=lb_add,.Release=lb_release,
                                        .AddItem=add_item,.RemoveItem=remove_item};
static ITfKeystrokeMgrVtbl km_table={.QueryInterface=km_query,.AddRef=km_add,.Release=km_release,
                                      .UnadviseKeyEventSink=unadvise_key};
static ITfThreadMgrVtbl tm_table={.QueryInterface=tm_query,.AddRef=tm_add,.Release=tm_release,
                                   .GetFocus=no_focus};
static ITfLangBarItemMgr reject_manager={&lb_table};
static ITfKeystrokeMgr key_manager={&km_table};
static ITfThreadMgr mgr={&tm_table};

#define CHECK(x) do { if (!(x)) { fwprintf(stderr,L"FAIL line %d (last Win32 error %lu)\n",__LINE__,GetLastError()); return 1; } } while(0)

static int launch_isolated(const wchar_t *dll, const wchar_t *failed_dll) {
    wchar_t name[64], station[256], desktop_path[330], exe[32768], command[32768];
    DWORD size=0, code=1;
    swprintf_s(name,64,L"HuFuIssue23-%lu",GetCurrentProcessId());
    HDESK desktop=CreateDesktopW(name,NULL,NULL,0,GENERIC_ALL,NULL);
    CHECK(desktop);
    CHECK(GetUserObjectInformationW(GetProcessWindowStation(),UOI_NAME,station,sizeof(station),&size));
    CHECK(swprintf_s(desktop_path,330,L"%ls\\%ls",station,name)>0);
    CHECK(GetModuleFileNameW(NULL,exe,32768));
    CHECK(swprintf_s(command,32768,L"\"%ls\" --isolated %ls \"%ls\" \"%ls\"",exe,name,dll,failed_dll)>0);
    STARTUPINFOW start={ .cb=sizeof(start), .lpDesktop=desktop_path, .dwFlags=STARTF_USESTDHANDLES };
    start.hStdOutput=GetStdHandle(STD_OUTPUT_HANDLE);
    start.hStdError=GetStdHandle(STD_ERROR_HANDLE);
    start.hStdInput=GetStdHandle(STD_INPUT_HANDLE);
    PROCESS_INFORMATION child={0};
    CHECK(CreateProcessW(exe,command,NULL,NULL,TRUE,CREATE_NO_WINDOW,NULL,NULL,&start,&child));
    DWORD wait=WaitForSingleObject(child.hProcess,120000);
    if(wait==WAIT_TIMEOUT) { TerminateProcess(child.hProcess,124); WaitForSingleObject(child.hProcess,5000); }
    CHECK(GetExitCodeProcess(child.hProcess,&code));
    CloseHandle(child.hProcess); CloseHandle(child.hThread); CloseDesktop(desktop);
    return (int)code;
}

int wmain(int argc, wchar_t **argv) {
    if(argc==3) return launch_isolated(argv[1],argv[2]);
    if(argc!=5 || wcscmp(argv[1],L"--isolated")) return 2;
    wchar_t desktop[256]; DWORD bytes=0;
    CHECK(GetUserObjectInformationW(GetThreadDesktop(GetCurrentThreadId()),UOI_NAME,
                                    desktop,sizeof(desktop),&bytes));
    CHECK(!wcsncmp(desktop,L"HuFuIssue23-",12) && !wcscmp(desktop,argv[2]));
    CHECK(ImmDisableIME((DWORD)-1));
    const wchar_t *dll=argv[3], *failed_dll=argv[4];
    CHECK(SetEnvironmentVariableW(L"HUFU_TSF_PROBE_ONLY",L"1"));
    CHECK(SetEnvironmentVariableW(L"HUFU_ISSUE23_PRIVATE_DESKTOP",L"1"));
    HWND blank = CreateWindowExW(0,L"STATIC",L"No editable control",WS_OVERLAPPED,
                                 0,0,160,60,NULL,NULL,NULL,NULL);
    CHECK(blank && !GetWindow(blank,GW_CHILD));
    CHECK(GetModuleHandleW(L"hufu_tsf.dll") == NULL);
    HMODULE failed = LoadLibraryExW(failed_dll,NULL,LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR|LOAD_LIBRARY_SEARCH_SYSTEM32);
    DWORD loader_error = GetLastError();
    CHECK(!failed && loader_error == ERROR_DLL_INIT_FAILED && !GetModuleHandleW(failed_dll));
    CHECK(SUCCEEDED(CoInitializeEx(NULL,COINIT_APARTMENTTHREADED)));
    wchar_t abi[8] = {0};
    GetEnvironmentVariableW(L"HUFU_TLS_CONTROL",abi,8);
    const int cycles = !wcscmp(abi,L"msvc") ? 50 : 6;
    for(int i=0;i<cycles;++i) {
        DWORD sample=TlsAlloc();
        if(sample!=TLS_OUT_OF_INDEXES) TlsFree(sample);
        wprintf(L"cycle=%d completed=%d probe_tls_index=%lu\n",i+1,i,sample);
        fflush(stdout);
        CHECK(!GetModuleHandleW(dll));
        HMODULE module=LoadLibraryExW(dll,NULL,LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR|LOAD_LIBRARY_SEARCH_SYSTEM32);
        CHECK(module);
        wprintf(L"fixture_base=%p\n",(void*)module); fflush(stdout);
        GetClass get=(GetClass)GetProcAddress(module,"DllGetClassObject");
        ComponentTest test=(ComponentTest)GetProcAddress(module,"hufu_issue23_component_test");
        typedef SIZE_T (WINAPI *Count)(void);
        Count count=(Count)GetProcAddress(module,"hufu_issue23_published_targets");
        CHECK(get && test && count && count()==0);
        IClassFactory *factory=NULL;
        CHECK(get(&tip_clsid,&IID_IClassFactory,(void**)&factory)==S_OK && factory);
        void *bad=NULL;
        CHECK(IClassFactory_CreateInstance(factory,NULL,&GUID_NULL,&bad)==E_NOINTERFACE && !bad);
        ITfTextInputProcessor *tip=NULL;
        CHECK(SUCCEEDED(IClassFactory_CreateInstance(factory,NULL,&IID_ITfTextInputProcessor,(void**)&tip)) && tip);
        CHECK(FAILED(ITfTextInputProcessor_Activate(tip,NULL,1)));
        expose_managers=FALSE; accept_item=FALSE; mgr_refs=lang_refs=key_refs=1;
        CHECK(ITfTextInputProcessor_Activate(tip,&mgr,1)==E_NOINTERFACE && mgr_refs==1);
        CHECK(SUCCEEDED(ITfTextInputProcessor_Deactivate(tip)));
        expose_managers=TRUE;
        LONG starting_add=add_calls, starting_remove=remove_calls;
        // Real TIP entry points against a manager with no focused document.
        // Optional language-bar denial still leaves an active TIP.
        CHECK(ITfTextInputProcessor_Activate(tip,&mgr,1)==S_OK && count()==0 && add_calls==starting_add+1);
        CHECK(ITfTextInputProcessor_Deactivate(tip)==S_OK && !stored_item);
        accept_item=TRUE;
        CHECK(ITfTextInputProcessor_Activate(tip,&mgr,1)==S_OK && count()==1 && stored_item);
        CHECK(ITfTextInputProcessor_Deactivate(tip)==S_OK && count()==0 && !stored_item);
        CHECK(remove_calls==starting_remove+1 && mgr_refs==1 && lang_refs==1 && key_refs==1);
        CHECK(ITfTextInputProcessor_Deactivate(tip)==S_OK && remove_calls==starting_remove+1);
        accept_item=FALSE;
        ITfTextInputProcessor_Release(tip);
        IClassFactory_Release(factory);
        LONG before=add_calls;
        DWORD code=test(&reject_manager);
        if(code) fwprintf(stderr,L"component assertion %lu, iteration %d\n",code,i);
        CHECK(code==0 && add_calls==before+1);
        CHECK(FreeLibrary(module));
        ULONGLONG deadline=GetTickCount64()+5000;
        while(GetModuleHandleW(dll) && GetTickCount64()<deadline) Sleep(1);
        CHECK(!GetModuleHandleW(dll));
    }
    CHECK(!GetModuleHandleW(L"hufu_tsf.dll"));
    CHECK(DestroyWindow(blank));
    CoUninitialize();
    wprintf(L"PASS private_desktop=1 no_edit=1 attach_failure=1114 cycles=%d additem_calls=%ld normal_deactivate=%ld fully_unmapped=%d\n",cycles,add_calls,remove_calls,cycles);
    return 0;
}
