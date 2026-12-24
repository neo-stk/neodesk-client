#include "pch.h"

#include <Windows.h>
#include <winspool.h>
#include <setupapi.h>
#include <sddl.h>
#include <memory>
#include <string>
#include <functional>
#include <vector>
#include <iostream>

#include "Common.h"

#pragma comment(lib, "setupapi.lib")
#pragma comment(lib, "winspool.lib")
#pragma comment(lib, "advapi32.lib")

namespace RemotePrinter
{
#define HRESULT_ERR_ELEMENT_NOT_FOUND 0x80070490

    // Windows' own drivers, from its driver store, the first one there is
    // taken (libs/remote_printer/src/lib.rs says why), and a port that forgets the
    // pages: the queue keeps them for the service (libs/remote_printer/src/jobs.rs).
    // Only the printer carries the app name, and that arrives at runtime so one
    // dll serves every custom client.
    LPCWCH PRINTER_DRIVER_NAMES[] = {
        L"Microsoft Print To PDF", L"Microsoft Software Printer Driver", L"Microsoft XPS Class Driver"};
    LPCWCH PRINTER_PORT = L"nul:";
    LPCWCH CLOSED_PRINTER = L"D:P(A;;0xF000C;;;SY)(A;OIIO;0xF0030;;;SY)(A;;0xF0004;;;BA)(A;OIIO;0xF0030;;;BA)(A;OIIO;0xF0030;;;CO)";
    // The driver of versions up to 1.6.1. Its port had the printer's name.
    LPCWCH OLD_PRINTER_DRIVER_NAME = L"RustDesk v4 Printer Driver";
    // How often to try to remove them, a second apart
    const int OLD_PARTS_ATTEMPTS = 10;
    LPCWCH RD_DEFAULT_APP_NAME = L"RustDesk";
    LPCWCH XCV_MONITOR_LOCAL_PORT = L",XcvMonitor Local Port";

    static std::wstring printerNameOf(const std::wstring &appName)
    {
        return (appName.empty() ? std::wstring(RD_DEFAULT_APP_NAME) : appName) + L" Printer";
    }

    using FuncEnum = std::function<BOOL(DWORD level, LPBYTE pDriverInfo, DWORD cbBuf, LPDWORD pcbNeeded, LPDWORD pcReturned)>;
    template <typename T, typename R>
    using FuncOnData = std::function<std::shared_ptr<R>(const T &)>;
    template <typename R>
    using FuncOnNoData = std::function<std::shared_ptr<R>()>;

    template <class T, class R>
    std::shared_ptr<R> commonEnum(std::wstring funcName, FuncEnum func, DWORD level, FuncOnData<T, R> onData, FuncOnNoData<R> onNoData)
    {
        DWORD needed = 0;
        DWORD returned = 0;
        func(level, NULL, 0, &needed, &returned);
        if (needed == 0)
        {
            return onNoData();
        }

        std::vector<BYTE> buffer(needed);
        if (!func(level, buffer.data(), needed, &needed, &returned))
        {
            return nullptr;
        }

        T *pPortInfo = reinterpret_cast<T *>(buffer.data());
        for (DWORD i = 0; i < returned; i++)
        {
            auto r = onData(pPortInfo[i]);
            if (r)
            {
                return r;
            }
        }
        return onNoData();
    }

    BOOL isNameEqual(LPCWSTR lhs, LPCWSTR rhs)
    {
        // https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-lstrcmpiw
        // For some locales, the lstrcmpi function may be insufficient.
        // If this occurs, use `CompareStringEx` to ensure proper comparison.
        // For example, in Japan call with the NORM_IGNORECASE, NORM_IGNOREKANATYPE, and NORM_IGNOREWIDTH values to achieve the most appropriate non-exact string comparison.
        // Note that specifying these values slows performance, so use them only when necessary.
        //
        //  No need to consider `CompareStringEx` for now.
        return lstrcmpiW(lhs, rhs) == 0 ? TRUE : FALSE;
    }

    BOOL enumPrinterPort(
        DWORD level,
        LPBYTE pPortInfo,
        DWORD cbBuf,
        LPDWORD pcbNeeded,
        LPDWORD pcReturned)
    {
        // https://learn.microsoft.com/en-us/windows/win32/printdocs/enumports
        // This is a blocking or synchronous function and might not return immediately.
        // How quickly this function returns depends on run-time factors
        // such as network status, print server configuration, and printer driver implementation factors that are difficult to predict when writing an application.
        // Calling this function from a thread that manages interaction with the user interface could make the application appear to be unresponsive.
        return EnumPortsW(NULL, level, pPortInfo, cbBuf, pcbNeeded, pcReturned);
    }

    BOOL isPortExists(LPCWSTR port)
    {
        auto onData = [port](const PORT_INFO_2 &info)
        {
            if (isNameEqual(info.pPortName, port) == TRUE) {
                return std::shared_ptr<BOOL>(new BOOL(TRUE));
            }
            else {
                return std::shared_ptr<BOOL>(nullptr);
            } };
        auto onNoData = []()
        { return nullptr; };
        auto res = commonEnum<PORT_INFO_2, BOOL>(L"EnumPortsW", enumPrinterPort, 2, onData, onNoData);
        if (res == nullptr)
        {
            return false;
        }
        else
        {
            return *res;
        }
    }

    BOOL executeOnLocalPort(LPCWSTR port, LPCWSTR command)
    {
        PRINTER_DEFAULTSW dft = {0};
        dft.DesiredAccess = SERVER_WRITE;
        HANDLE hMonitor = NULL;
        if (OpenPrinterW(const_cast<LPWSTR>(XCV_MONITOR_LOCAL_PORT), &hMonitor, &dft) == FALSE)
        {
            return FALSE;
        }

        DWORD outputNeeded = 0;
        DWORD status = 0;
        if (XcvDataW(hMonitor, command, (LPBYTE)port, (lstrlenW(port) + 1) * 2, NULL, 0, &outputNeeded, &status) == FALSE)
        {
            const DWORD error = GetLastError();
            ClosePrinter(hMonitor);
            SetLastError(error);
            return FALSE;
        }

        ClosePrinter(hMonitor);
        return TRUE;
    }

    BOOL addLocalPort(LPCWSTR port)
    {
        return executeOnLocalPort(port, L"AddPort");
    }

    BOOL deleteLocalPort(LPCWSTR port)
    {
        return executeOnLocalPort(port, L"DeletePort");
    }

    BOOL checkAddLocalPort(LPCWSTR port)
    {
        if (!isPortExists(port))
        {
            return addLocalPort(port);
        }
        return TRUE;
    }

    std::wstring getPrinterInstalledOnPort(LPCWSTR port);

    BOOL checkDeleteLocalPort(LPCWSTR port)
    {
        if (isPortExists(port))
        {
            if (getPrinterInstalledOnPort(port) != L"")
            {
                WcaLog(LOGMSG_STANDARD, "The printer is installed on the port. Please remove the printer first.\n");
                SetLastError(ERROR_BUSY);
                return FALSE;
            }
            return deleteLocalPort(port);
        }
        return TRUE;
    }

    BOOL enumPrinterDriver(
        DWORD level,
        LPBYTE pDriverInfo,
        DWORD cbBuf,
        LPDWORD pcbNeeded,
        LPDWORD pcReturned)
    {
        // https://learn.microsoft.com/en-us/windows/win32/printdocs/enumprinterdrivers
        // This is a blocking or synchronous function and might not return immediately.
        // How quickly this function returns depends on run-time factors
        // such as network status, print server configuration, and printer driver implementation factors that are difficult to predict when writing an application.
        // Calling this function from a thread that manages interaction with the user interface could make the application appear to be unresponsive.
        return EnumPrinterDriversW(
            NULL,
            NULL,
            level,
            pDriverInfo,
            cbBuf,
            pcbNeeded,
            pcReturned);
    }

    std::wstring findInf(LPCWSTR name)
    {
        auto onData = [name](const DRIVER_INFO_8W &info)
        {
            if (isNameEqual(name, info.pName) == TRUE)
            {
                return std::shared_ptr<std::wstring>(new std::wstring(info.pszInfPath));
            }
            else
            {
                return std::shared_ptr<std::wstring>(nullptr);
            } };
        auto onNoData = []()
        { return nullptr; };
        auto res = commonEnum<DRIVER_INFO_8W, std::wstring>(L"EnumPrinterDriversW", enumPrinterDriver, 8, onData, onNoData);
        if (res == nullptr)
        {
            return L"";
        }
        else
        {
            return *res;
        }
    }

    BOOL deletePrinterDriver(LPCWSTR name)
    {
        // If the printer is used after the spooler service is started. E.g., printing a document through RustDesk Printer.
        // `DeletePrinterDriverExW()` may fail with `ERROR_PRINTER_DRIVER_IN_USE`(3001, 0xBB9).
        // We can only ignore this error for now.
        // Though restarting the spooler service is a solution, it's not a good idea to restart the service.
        // 
        // Deleting the printer driver after deleting the printer is a common practice.
        // No idea why `DeletePrinterDriverExW()` fails with `ERROR_UNKNOWN_PRINTER_DRIVER` after using the printer once.
        // https://github.com/ChromiumWebApps/chromium/blob/c7361d39be8abd1574e6ce8957c8dbddd4c6ccf7/cloud_print/virtual_driver/win/install/setup.cc#L422
        // AnyDesk printer driver and the simplest printer driver also have the same issue.
        BOOL res = DeletePrinterDriverExW(NULL, NULL, const_cast<LPWSTR>(name), DPD_DELETE_ALL_FILES, 0);
        if (res == FALSE)
        {
            DWORD error = GetLastError();
            if (error == ERROR_UNKNOWN_PRINTER_DRIVER)
            {
                return TRUE;
            }
            else
            {
                WcaLog(LOGMSG_STANDARD, "Failed to delete printer driver. Error (%d)\n", error);
                SetLastError(error);
            }
        }
        return res;
    }

    BOOL deletePrinterDriverPackage(const std::wstring &inf)
    {
        // https://learn.microsoft.com/en-us/windows/win32/printdocs/deleteprinterdriverpackage
        // This function is a blocking or synchronous function and might not return immediately.
        // How quickly this function returns depends on run-time factors such as network status, print server configuration, and printer driver implementation factors that are difficult to predict when writing an application.
        // Calling this function from a thread that manages interaction with the user interface could make the application appear to be unresponsive.
        int tries = 3;
        HRESULT result = S_FALSE;
        while ((result = DeletePrinterDriverPackage(NULL, inf.c_str(), NULL)) != S_OK)
        {
            if (result == HRESULT_ERR_ELEMENT_NOT_FOUND)
            {
                return TRUE;
            }

            WcaLog(LOGMSG_STANDARD, "Failed to delete printer driver package. HRESULT (%d)\n", result);
            tries--;
            if (tries <= 0)
            {
                return FALSE;
            }
            Sleep(2000);
        }
        return TRUE;
    }

    BOOL uninstallDriver(LPCWSTR name)
    {
        auto infFile = findInf(name);
        if (!deletePrinterDriver(name))
        {
            return FALSE;
        }
        if (infFile != L"" && !deletePrinterDriverPackage(infFile))
        {
            return FALSE;
        }
        return TRUE;
    }

    BOOL installWindowsDriver(LPCWSTR name)
    {
        HRESULT result = InstallPrinterDriverFromPackage(NULL, NULL, name, NULL, 0);
        if (result != S_OK)
        {
            WcaLog(LOGMSG_STANDARD, "Installing Windows' printer driver failed. HRESULT (0x%08X)\n", result);
        }
        return result == S_OK;
    }

    BOOL enumLocalPrinter(
        DWORD level,
        LPBYTE pPrinterInfo,
        DWORD cbBuf,
        LPDWORD pcbNeeded,
        LPDWORD pcReturned)
    {
        // https://learn.microsoft.com/en-us/windows/win32/printdocs/enumprinters
        // This is a blocking or synchronous function and might not return immediately.
        // How quickly this function returns depends on run-time factors
        // such as network status, print server configuration, and printer driver implementation factors that are difficult to predict when writing an application.
        // Calling this function from a thread that manages interaction with the user interface could make the application appear to be unresponsive.
        return EnumPrintersW(PRINTER_ENUM_LOCAL, NULL, level, pPrinterInfo, cbBuf, pcbNeeded, pcReturned);
    }

    BOOL isPrinterAdded(LPCWSTR name)
    {
        auto onData = [name](const PRINTER_INFO_1W &info)
        {
            if (isNameEqual(name, info.pName) == TRUE)
            {
                return std::shared_ptr<BOOL>(new BOOL(TRUE));
            }
            else
            {
                return std::shared_ptr<BOOL>(nullptr);
            } };
        auto onNoData = []()
        { return nullptr; };
        auto res = commonEnum<PRINTER_INFO_1W, BOOL>(L"EnumPrintersW", enumLocalPrinter, 1, onData, onNoData);
        if (res == nullptr)
        {
            return FALSE;
        }
        else
        {
            return *res;
        }
    }

    std::wstring getPrinterInstalledOnPort(LPCWSTR port)
    {
        auto onData = [port](const PRINTER_INFO_2W &info)
        {
            if (isNameEqual(port, info.pPortName) == TRUE)
            {
                return std::shared_ptr<std::wstring>(new std::wstring(info.pPrinterName));
            }
            else
            {
                return std::shared_ptr<std::wstring>(nullptr);
            } };
        auto onNoData = []()
        { return nullptr; };
        auto res = commonEnum<PRINTER_INFO_2W, std::wstring>(L"EnumPrintersW", enumLocalPrinter, 2, onData, onNoData);
        if (res == nullptr)
        {
            return L"";
        }
        else
        {
            return *res;
        }
    }

    // Whether a printer other than `name` uses the driver
    BOOL isDriverOfAnother(LPCWSTR driver, LPCWSTR name)
    {
        auto onData = [driver, name](const PRINTER_INFO_2W &info)
        {
            const bool another = isNameEqual(driver, info.pDriverName) == TRUE && isNameEqual(name, info.pPrinterName) == FALSE;
            return another ? std::shared_ptr<BOOL>(new BOOL(TRUE)) : std::shared_ptr<BOOL>(nullptr);
        };
        auto onNoData = []()
        { return nullptr; };
        return commonEnum<PRINTER_INFO_2W, BOOL>(L"EnumPrintersW", enumLocalPrinter, 2, onData, onNoData) == nullptr ? FALSE : TRUE;
    }

    BOOL addPrinter(LPCWSTR name, LPCWSTR driver, LPCWSTR port)
    {
        PRINTER_INFO_2W printerInfo = {0};
        printerInfo.pPrinterName = const_cast<LPWSTR>(name);
        printerInfo.pPortName = const_cast<LPWSTR>(port);
        printerInfo.pDriverName = const_cast<LPWSTR>(driver);
        printerInfo.pPrintProcessor = const_cast<LPWSTR>(L"WinPrint");
        printerInfo.pDatatype = const_cast<LPWSTR>(L"RAW");
        // A printed job stays until the service took it
        printerInfo.Attributes = PRINTER_ATTRIBUTE_LOCAL | PRINTER_ATTRIBUTE_KEEPPRINTEDJOBS;
        HANDLE hPrinter = AddPrinterW(NULL, 2, (LPBYTE)&printerInfo);
        if (hPrinter == NULL)
        {
            return FALSE;
        }
        // Nobody may print until the service lets somebody (NOBODY in
        // libs/remote_printer/src/access.rs)
        DWORD closed = ERROR_SUCCESS;
        PRINTER_INFO_3 rights = {0};
        if (ConvertStringSecurityDescriptorToSecurityDescriptorW(CLOSED_PRINTER, SDDL_REVISION_1, &rights.pSecurityDescriptor, NULL) == FALSE ||
            SetPrinterW(hPrinter, 3, (LPBYTE)&rights, 0) == FALSE)
        {
            // Open to everybody: rather none
            const DWORD error = GetLastError();
            WcaLog(LOGMSG_STANDARD, "Failed to close the printer, error (%d)\n", error);
            DeletePrinter(hPrinter);
            closed = error == ERROR_SUCCESS ? ERROR_ACCESS_DENIED : error;
        }
        if (rights.pSecurityDescriptor != NULL)
        {
            LocalFree(rights.pSecurityDescriptor);
        }
        ClosePrinter(hPrinter);
        SetLastError(closed);
        return closed == ERROR_SUCCESS ? TRUE : FALSE;
    }

    VOID deletePrinter(LPCWSTR name)
    {
        PRINTER_DEFAULTSW dft = {0};
        dft.DesiredAccess = PRINTER_ALL_ACCESS;
        HANDLE hPrinter = NULL;
        if (OpenPrinterW(const_cast<LPWSTR>(name), &hPrinter, &dft) == FALSE)
        {
            DWORD error = GetLastError();
            if (error == ERROR_INVALID_PRINTER_NAME)
            {
                return;
            }
            WcaLog(LOGMSG_STANDARD, "Failed to open printer. error (%d)\n", error);
            return;
        }

        if (SetPrinterW(hPrinter, 0, NULL, PRINTER_CONTROL_PURGE) == FALSE)
        {
            ClosePrinter(hPrinter);
            WcaLog(LOGMSG_STANDARD, "Failed to purge printer queue. error (%d)\n", GetLastError());
            return;
        }

        if (DeletePrinter(hPrinter) == FALSE)
        {
            ClosePrinter(hPrinter);
            WcaLog(LOGMSG_STANDARD, "Failed to delete printer. error (%d)\n", GetLastError());
            return;
        }

        ClosePrinter(hPrinter);
    }

    // The uninstall of a printer that was there runs before this one, on an
    // update too (UninstallPrinter in Package/Components/RustDesk.wxs).
    VOID installUpdatePrinter(const std::wstring &appName)
    {
        const std::wstring printerName = printerNameOf(appName);
        deletePrinter(printerName.c_str());
        if (!checkAddLocalPort(PRINTER_PORT))
        {
            WcaLog(LOGMSG_STANDARD, "Failed to add the printer's port, error (%d)\n", GetLastError());
            return;
        }
        for (LPCWCH driver : PRINTER_DRIVER_NAMES)
        {
            if (!installWindowsDriver(driver))
            {
                continue;
            }
            if (addPrinter(printerName.c_str(), driver, PRINTER_PORT))
            {
                WcaLog(LOGMSG_STANDARD, "Printer installed successfully\n");
                return;
            }
            WcaLog(LOGMSG_STANDARD, "Failed to add the printer, error (%d)\n", GetLastError());
        }
    }

    VOID uninstallPrinter(const std::wstring &appName)
    {
        const std::wstring printerName = printerNameOf(appName);

        HANDLE hServer = NULL;
        if (OpenPrinterW(NULL, &hServer, NULL) == FALSE)
        {
            // Stopped or switched off: every step would wait for it in vain
            WcaLog(LOGMSG_STANDARD, "Windows' print spooler doesn't answer, error (%d)\n", GetLastError());
            return;
        }
        ClosePrinter(hServer);

        deletePrinter(printerName.c_str());
        WcaLog(LOGMSG_STANDARD, "Deleted the printer\n");
        // Desktop and the Companion had one driver together: it stays for the other
        const BOOL keepDriver = isDriverOfAnother(OLD_PRINTER_DRIVER_NAME, printerName.c_str());
        // While something still has the printer open, such as a program that
        // lists printers, Windows keeps it, and with it the driver and the port
        for (int attempt = 1; attempt <= OLD_PARTS_ATTEMPTS; attempt++)
        {
            SetLastError(ERROR_SUCCESS);
            const BOOL driverGone = keepDriver ? TRUE : uninstallDriver(OLD_PRINTER_DRIVER_NAME);
            const DWORD driverError = driverGone ? ERROR_SUCCESS : GetLastError();
            const BOOL portGone = checkDeleteLocalPort(printerName.c_str());
            const DWORD portError = portGone ? ERROR_SUCCESS : GetLastError();
            if (driverGone && portGone)
            {
                WcaLog(LOGMSG_STANDARD, "No old printer driver or port is left\n");
                return;
            }
            // Waiting helps only while something is in use
            if (driverError != ERROR_PRINTER_DRIVER_IN_USE && portError != ERROR_BUSY)
            {
                break;
            }
            if (attempt < OLD_PARTS_ATTEMPTS)
            {
                Sleep(1000);
            }
        }
        WcaLog(LOGMSG_STANDARD, "An old printer driver or port stays\n");
    }
}
