#ifndef NEODESK_RUNNER_SERVICE_CONTROL_H_
#define NEODESK_RUNNER_SERVICE_CONTROL_H_

#include <windows.h>
#include <shellapi.h>
#include <winsvc.h>

#include <cstdio>
#include <cwchar>
#include <memory>
#include <optional>
#include <string>
#include <string_view>
#include <type_traits>

namespace service_control {

using ServiceHandle = std::unique_ptr<std::remove_pointer_t<SC_HANDLE>,
                                      decltype(&CloseServiceHandle)>;
constexpr DWORD kStopTimeoutMilliseconds = 30000;
constexpr DWORD kPollIntervalMilliseconds = 100;
// A setup script waits for this process, and Windows can take any time to
// answer: longer than a service may take to stop and to start.
constexpr DWORD kCommandTimeoutMilliseconds = 90000;

// Ends the process with ERROR_TIMEOUT, so the script does the step itself.
inline DWORD WINAPI EndWhenTooLong(void*) {
  Sleep(kCommandTimeoutMilliseconds);
  TerminateProcess(GetCurrentProcess(), ERROR_TIMEOUT);
  return 0;
}

inline DWORD StopService(SC_HANDLE service) {
  SERVICE_STATUS_PROCESS status{};
  DWORD bytes_needed = 0;
  if (!QueryServiceStatusEx(service, SC_STATUS_PROCESS_INFO,
                            reinterpret_cast<BYTE*>(&status), sizeof(status),
                            &bytes_needed)) {
    return GetLastError();
  }
  if (status.dwCurrentState == SERVICE_STOPPED) {
    return ERROR_SUCCESS;
  }
  if (status.dwCurrentState != SERVICE_STOP_PENDING) {
    SERVICE_STATUS stopped{};
    if (!ControlService(service, SERVICE_CONTROL_STOP, &stopped)) {
      const DWORD error = GetLastError();
      return error == ERROR_SERVICE_NOT_ACTIVE ? ERROR_SUCCESS : error;
    }
  }
  // The installer may remove files next; accepting STOP alone does not mean
  // the service has reached SERVICE_STOPPED.
  const ULONGLONG started = GetTickCount64();
  while (status.dwCurrentState != SERVICE_STOPPED) {
    if (GetTickCount64() - started >= kStopTimeoutMilliseconds) {
      return ERROR_TIMEOUT;
    }
    Sleep(kPollIntervalMilliseconds);
    if (!QueryServiceStatusEx(service, SC_STATUS_PROCESS_INFO,
                              reinterpret_cast<BYTE*>(&status), sizeof(status),
                              &bytes_needed)) {
      return GetLastError();
    }
  }
  return ERROR_SUCCESS;
}

inline DWORD RemoveService(const wchar_t* name) {
  ServiceHandle manager(OpenSCManagerW(nullptr, nullptr, SC_MANAGER_CONNECT),
                        CloseServiceHandle);
  if (!manager) {
    return GetLastError();
  }
  ServiceHandle service(
      OpenServiceW(manager.get(), name,
                   SERVICE_STOP | SERVICE_QUERY_STATUS | DELETE),
      CloseServiceHandle);
  if (!service) {
    const DWORD error = GetLastError();
    return error == ERROR_SERVICE_DOES_NOT_EXIST ? ERROR_SUCCESS : error;
  }
  const DWORD stopped = StopService(service.get());
  if (stopped != ERROR_SUCCESS) {
    // The uninstall script must still reach its taskkill cleanup.
    std::fwprintf(stderr,
                  L"Service did not stop cleanly: Windows error %lu\n", stopped);
  }
  if (DeleteService(service.get())) {
    return ERROR_SUCCESS;
  }
  const DWORD error = GetLastError();
  return error == ERROR_SERVICE_MARKED_FOR_DELETE ? ERROR_SUCCESS : error;
}

// Restarts the service after a crash: 5, 10 and 30 seconds later, counting
// anew each day. The service runs without these rules too, so a failure here
// only shows in the output.
inline void SetRestartRules(SC_HANDLE service) {
  SC_ACTION actions[] = {{SC_ACTION_RESTART, 5000},
                         {SC_ACTION_RESTART, 10000},
                         {SC_ACTION_RESTART, 30000}};
  SERVICE_FAILURE_ACTIONSW rules{};
  rules.dwResetPeriod = 86400;
  rules.cActions = ARRAYSIZE(actions);
  rules.lpsaActions = actions;
  SERVICE_FAILURE_ACTIONS_FLAG flag{TRUE};
  if (!ChangeServiceConfig2W(service, SERVICE_CONFIG_FAILURE_ACTIONS, &rules) ||
      !ChangeServiceConfig2W(service, SERVICE_CONFIG_FAILURE_ACTIONS_FLAG,
                             &flag)) {
    std::fwprintf(stderr, L"The restart rules were not set: Windows error %lu\n",
                  GetLastError());
  }
}

inline DWORD Start(SC_HANDLE service) {
  if (StartServiceW(service, 0, nullptr)) {
    return ERROR_SUCCESS;
  }
  const DWORD error = GetLastError();
  return error == ERROR_SERVICE_ALREADY_RUNNING ? ERROR_SUCCESS : error;
}

inline DWORD StartInstalledService(const wchar_t* name) {
  ServiceHandle manager(OpenSCManagerW(nullptr, nullptr, SC_MANAGER_CONNECT),
                        CloseServiceHandle);
  if (!manager) {
    return GetLastError();
  }
  ServiceHandle service(OpenServiceW(manager.get(), name, SERVICE_START),
                        CloseServiceHandle);
  return service ? Start(service.get()) : GetLastError();
}

// Creates the service, or points an existing one at `executable`, and starts
// it. The same as create_service in src/platform/windows/install_commands.rs,
// which the installer falls back to when this fails.
inline DWORD CreateAndStartService(const wchar_t* name,
                                   const wchar_t* executable) {
  if (!*executable || wcschr(executable, L'"')) {
    return ERROR_INVALID_PARAMETER;
  }
  const std::wstring binary_path =
      L"\"" + std::wstring(executable) + L"\" --service";
  const std::wstring display_name = std::wstring(name) + L" Service";
  // SERVICE_START is needed for the restart rules too
  constexpr DWORD kAccess = SERVICE_START | SERVICE_CHANGE_CONFIG;
  ServiceHandle manager(
      OpenSCManagerW(nullptr, nullptr,
                     SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE),
      CloseServiceHandle);
  if (!manager) {
    return GetLastError();
  }
  ServiceHandle service(
      CreateServiceW(manager.get(), name, display_name.c_str(), kAccess,
                     SERVICE_WIN32_OWN_PROCESS, SERVICE_AUTO_START,
                     SERVICE_ERROR_NORMAL, binary_path.c_str(), nullptr,
                     nullptr, nullptr, nullptr, nullptr),
      CloseServiceHandle);
  if (!service) {
    if (GetLastError() != ERROR_SERVICE_EXISTS) {
      return GetLastError();
    }
    service.reset(OpenServiceW(manager.get(), name, kAccess));
    if (!service ||
        !ChangeServiceConfigW(service.get(), SERVICE_NO_CHANGE,
                              SERVICE_AUTO_START, SERVICE_NO_CHANGE,
                              binary_path.c_str(), nullptr, nullptr, nullptr,
                              nullptr, nullptr, nullptr)) {
      return GetLastError();
    }
  }
  SetRestartRules(service.get());
  return Start(service.get());
}

inline DWORD RunCommand(int count, wchar_t** args) {
  // neodesk.exe --service-control <operation> <service> [<executable>]
  if (count < 4) {
    return ERROR_BAD_ARGUMENTS;
  }
  if (!*args[3]) {
    return ERROR_INVALID_PARAMETER;
  }
  const std::wstring_view operation(args[2]);
  if (operation == L"create" && count == 5) {
    return CreateAndStartService(args[3], args[4]);
  }
  if (operation == L"start" && count == 4) {
    return StartInstalledService(args[3]);
  }
  if (operation == L"remove" && count == 4) {
    return RemoveService(args[3]);
  }
  return ERROR_BAD_ARGUMENTS;
}

// Keep these commands in the existing runner so installation/removal can control
// services before loading librustdesk.dll or initializing the UI. A Rust-side
// handler would first require that DLL to load. The header-only implementation
// keeps main.cpp as a dispatch hook without adding a CMake source entry; it is
// compiled into the existing EXE, not a separately packaged helper.
inline std::optional<DWORD> HandleCommand(const wchar_t* command_line) {
  constexpr std::wstring_view option = L"--service-control";
  const std::wstring_view arguments(command_line);
  if (arguments.compare(0, option.size(), option) != 0 ||
      (arguments.size() > option.size() && arguments[option.size()] != L' ' &&
       arguments[option.size()] != L'\t')) {
    return std::nullopt;
  }
  if (HANDLE timer = CreateThread(nullptr, 0, EndWhenTooLong, nullptr, 0,
                                  nullptr)) {
    CloseHandle(timer);
  }
  int count = 0;
  wchar_t** args = CommandLineToArgvW(GetCommandLineW(), &count);
  if (!args) {
    return GetLastError();
  }
  const DWORD result = RunCommand(count, args);
  LocalFree(args);
  if (result != ERROR_SUCCESS) {
    std::fwprintf(stderr,
                  L"NeoDesk service control failed with Windows error %lu\n",
                  result);
  }
  return result;
}

}  // namespace service_control

#endif  // NEODESK_RUNNER_SERVICE_CONTROL_H_
