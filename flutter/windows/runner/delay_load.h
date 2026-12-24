#ifndef NEODESK_RUNNER_DELAY_LOAD_H_
#define NEODESK_RUNNER_DELAY_LOAD_H_

#include <windows.h>
#include <delayimp.h>

#include <cstdlib>
#include <string>

// Flutter and the plugins load when the window first calls them
// (../CMakeLists.txt). By then the app has limited Windows' search for
// libraries to System32 (bootstrap in src/platform/windows.rs), so they are
// loaded by their full path beside the program, and what they need from there
// too.
namespace delay_load {

inline std::wstring BesideProgram(const char* library) {
  std::wstring path(32768, L'\0');
  path.resize(GetModuleFileNameW(nullptr, path.data(),
                                 static_cast<DWORD>(path.size())));
  path.resize(path.find_last_of(L'\\') + 1);
  // The names in the import table are plain ASCII
  for (const char* c = library; *c; ++c) {
    path.push_back(static_cast<wchar_t>(*c));
  }
  return path;
}

inline FARPROC WINAPI Load(unsigned notification, PDelayLoadInfo info) {
  if (notification != dliNotePreLoadLibrary) {
    return nullptr;
  }
  return reinterpret_cast<FARPROC>(LoadLibraryExW(
      BesideProgram(info->szDll).c_str(), nullptr,
      LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32));
}

// Windows names a missing library only when it loads with the program.
inline FARPROC WINAPI SayWhatIsMissing(unsigned notification,
                                       PDelayLoadInfo info) {
  if (notification == dliFailLoadLib) {
    const std::wstring text =
        BesideProgram(info->szDll) +
        L"\n\nThis file is missing or can't be loaded (Windows error " +
        std::to_wstring(info->dwLastError) + L"). Install the app again.";
    MessageBoxW(nullptr, text.c_str(), L"The window can't open",
                MB_OK | MB_ICONERROR | MB_SETFOREGROUND);
    ExitProcess(EXIT_FAILURE);
  }
  return nullptr;
}

}  // namespace delay_load

extern "C" const PfnDliHook __pfnDliNotifyHook2 = delay_load::Load;
extern "C" const PfnDliHook __pfnDliFailureHook2 = delay_load::SayWhatIsMissing;

#endif  // NEODESK_RUNNER_DELAY_LOAD_H_
