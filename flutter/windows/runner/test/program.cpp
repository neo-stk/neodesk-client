// The start of ../main.cpp with one library in place of Flutter: test.ps1.
#include "../service_control.h"
#include "../delay_load.h"

extern "C" __declspec(dllimport) int Answer();

int APIENTRY wWinMain(_In_ HINSTANCE, _In_opt_ HINSTANCE,
                      _In_ wchar_t* command_line, _In_ int) {
  if (auto result = service_control::HandleCommand(command_line)) {
    return static_cast<int>(*result);
  }
  // As bootstrap in src/platform/windows.rs
  if (!SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32 |
                                LOAD_LIBRARY_SEARCH_USER_DIRS) ||
      !SetDllDirectoryW(L"")) {
    return EXIT_FAILURE;
  }
  return Answer();
}
