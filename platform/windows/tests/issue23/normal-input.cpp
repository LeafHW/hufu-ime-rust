// Interactive acceptance host for a disposable Windows VM with the patched TIP.
// Usage: normal-input.exe <absolute implementation DLL> <expected committed text>
#define UNICODE
#define _UNICODE
#include <windows.h>
#include <imm.h>
#include <string>
#include <cstdio>

static std::wstring expected, implementation;
static HWND fields[2];
static unsigned stage;
static bool accepted;
static bool composing[2];

static bool correct_image() {
    HMODULE image = GetModuleHandleW(implementation.c_str());
    if (!image) return false;
    wchar_t path[32768];
    DWORD n = GetModuleFileNameW(image, path, 32768);
    return n && n < 32768 && !_wcsicmp(path, implementation.c_str());
}

static LRESULT CALLBACK frame(HWND w, UINT m, WPARAM p, LPARAM q) {
    if (m == WM_CREATE) {
        CreateWindowW(L"STATIC",L"Type with HuFu, commit, then click Check. Repeat in the second field.",
                      WS_CHILD|WS_VISIBLE,12,12,525,24,w,NULL,NULL,NULL);
        for (unsigned i=0;i<2;++i)
            fields[i]=CreateWindowExW(WS_EX_CLIENTEDGE,L"EDIT",L"",WS_CHILD|WS_VISIBLE|ES_AUTOHSCROLL,
                                      12,44+40*i,420,30,w,NULL,NULL,NULL);
        CreateWindowW(L"BUTTON",L"Check",WS_CHILD|WS_VISIBLE,440,45,78,31,w,(HMENU)1,NULL,NULL);
        SetFocus(fields[0]); return 0;
    }
    if (m==WM_COMMAND && LOWORD(p)==1 && HIWORD(p)==BN_CLICKED) {
        wchar_t text[512];
        GetWindowTextW(fields[stage],text,512);
        if (composing[stage] || expected != text || !correct_image()) {
            SetWindowTextW(w,L"Check failed: text, composition, or loaded DLL path"); return 0;
        }
        if (stage++ == 0) {
            SetFocus(fields[1]); SetWindowTextW(w,L"Repeat in the second field"); return 0;
        }
        accepted=true; DestroyWindow(w); return 0;
    }
    if (m==WM_DESTROY) { PostQuitMessage(0); return 0; }
    return DefWindowProcW(w,m,p,q);
}
static WNDPROC edit_proc[2];
static LRESULT CALLBACK observe_edit(HWND w, UINT m, WPARAM p, LPARAM q) {
    unsigned i=(w==fields[1]);
    if (m==WM_IME_STARTCOMPOSITION) composing[i]=true;
    if (m==WM_IME_ENDCOMPOSITION) composing[i]=false;
    return CallWindowProcW(edit_proc[i],w,m,p,q);
}
int wmain(int argc, wchar_t **argv) {
    if (argc!=3 || !*argv[2] || wcslen(argv[2])>=512) return 2;
    wchar_t path[32768]; DWORD n=GetFullPathNameW(argv[1],32768,path,nullptr);
    if (!n || n>=32768) return 2;
    expected=argv[2]; implementation=path;
    WNDCLASSW wc={}; wc.hInstance=GetModuleHandleW(NULL); wc.lpfnWndProc=frame;
    wc.hCursor=LoadCursorW(NULL,IDC_ARROW); wc.hbrBackground=(HBRUSH)(COLOR_WINDOW+1);
    wc.lpszClassName=L"HuFuIssue23Input";
    if (!RegisterClassW(&wc)) return 2;
    HWND w=CreateWindowW(wc.lpszClassName,L"HuFu input acceptance",WS_OVERLAPPEDWINDOW,
                         CW_USEDEFAULT,CW_USEDEFAULT,570,200,NULL,NULL,wc.hInstance,NULL);
    if (!w || !fields[0] || !fields[1]) return 2;
    for (unsigned i=0;i<2;++i) {
        edit_proc[i]=(WNDPROC)SetWindowLongPtrW(fields[i],GWLP_WNDPROC,(LONG_PTR)observe_edit);
        if (!edit_proc[i]) return 2;
    }
    ShowWindow(w,SW_SHOW); SetFocus(fields[0]);
    MSG msg; BOOL state;
    while ((state=GetMessageW(&msg,NULL,0,0))>0) { TranslateMessage(&msg); DispatchMessageW(&msg); }
    if (state<0 || !accepted) return 1;
    wprintf(L"PASS two committed strings and expected implementation path\n"); return 0;
}
