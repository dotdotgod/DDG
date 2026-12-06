#include <cstdint>

namespace {
constexpr bool IsSupportedWindowsVersion(std::uint32_t major, std::uint32_t build) {
    return major > 10 || (major == 10 && build >= 17763); // Windows 10 1809 (ConPTY)
}
}

// Compile the same predicate in the standalone installer fixture without Windows headers.
#ifndef DDG_INSTALLER_VERSION_PREDICATE_ONLY
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <msi.h>
#include <msiquery.h>
#include <restartmanager.h>
#include <algorithm>
#include <cstring>
#include <cwchar>
#include <string>
#include <vector>

namespace {
bool Property(MSIHANDLE session, const wchar_t* name, std::wstring& value, bool directory = false) {
    auto get = directory ? MsiGetTargetPathW : MsiGetPropertyW;
    wchar_t empty[1]{};
    DWORD size = 0;
    const auto rc = get(session, name, empty, &size);
    if (rc != ERROR_MORE_DATA && rc != ERROR_SUCCESS) return false;
    value.resize(++size);
    if (get(session, name, value.data(), &size) != ERROR_SUCCESS) return false;
    value.resize(size);
    return true;
}

int Message(MSIHANDLE session, INSTALLMESSAGE type, const std::wstring& text) {
    const auto record = MsiCreateRecord(1);
    if (!record) return 0;
    MsiRecordSetStringW(record, 0, L"[1]");
    MsiRecordSetStringW(record, 1, text.c_str());
    const int response = MsiProcessMessage(session, type, record);
    MsiCloseHandle(record);
    return response;
}

UINT Fail(MSIHANDLE session, const std::wstring& text) {
    Message(session, INSTALLMESSAGE_ERROR, text);
    return ERROR_INSTALL_FAILURE;
}

std::wstring Normalize(std::wstring path) {
    const auto first = path.find_first_not_of(L" \t");
    if (first == std::wstring::npos) return {};
    path = path.substr(first, path.find_last_not_of(L" \t") - first + 1);
    if (path.size() >= 2 && path.front() == L'"' && path.back() == L'"') path = path.substr(1, path.size() - 2);
    std::replace(path.begin(), path.end(), L'/', L'\\');
    while (!path.empty() && path.back() == L'\\') path.pop_back();
    return path;
}

bool Same(const std::wstring& a, const std::wstring& b) {
    return CompareStringOrdinal(a.c_str(), -1, b.c_str(), -1, TRUE) == CSTR_EQUAL;
}

// No RmShutdown/RmRestart: Restart Manager is used only to identify live image users.
bool InUse(const std::wstring& path) {
    const auto handle = CreateFileW(path.c_str(), GENERIC_READ | GENERIC_WRITE, 0, nullptr,
                                    OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, nullptr);
    if (handle == INVALID_HANDLE_VALUE) {
        const auto error = GetLastError();
        return error != ERROR_FILE_NOT_FOUND && error != ERROR_PATH_NOT_FOUND;
    }
    CloseHandle(handle);
    DWORD session{};
    wchar_t key[CCH_RM_SESSION_KEY + 1]{};
    if (RmStartSession(&session, 0, key) != ERROR_SUCCESS) return true;
    LPCWSTR filenames[] = {path.c_str()};
    auto status = RmRegisterResources(session, 1, filenames, 0, nullptr, 0, nullptr);
    UINT needed = 0, count = 0;
    DWORD reasons = 0;
    if (status == ERROR_SUCCESS) status = RmGetList(session, &needed, &count, nullptr, &reasons);
    RmEndSession(session);
    return status != ERROR_SUCCESS || needed != 0 || reasons != 0;
}
}

extern "C" __declspec(dllexport) UINT WINAPI CheckOsVersion(MSIHANDLE session) {
    using RtlGetVersionFn = LONG (WINAPI*)(OSVERSIONINFOW*);
    const auto ntdll = GetModuleHandleW(L"ntdll.dll");
    const auto address = ntdll ? GetProcAddress(ntdll, "RtlGetVersion") : nullptr;
    RtlGetVersionFn rtlGetVersion = nullptr;
    // Copy the Win32 function pointer representation without MSVC's C4191 cast warning.
    static_assert(sizeof(rtlGetVersion) == sizeof(address));
    if (address) std::memcpy(&rtlGetVersion, &address, sizeof(rtlGetVersion));
    OSVERSIONINFOW info{};
    info.dwOSVersionInfoSize = static_cast<DWORD>(sizeof(info));
    if (!rtlGetVersion || rtlGetVersion(&info) != 0 ||
        !IsSupportedWindowsVersion(info.dwMajorVersion, info.dwBuildNumber)) {
        return Fail(session, L"DDG requires Windows 10 version 1809 (build 17763) or later (64-bit).");
    }
    return ERROR_SUCCESS;
}

extern "C" __declspec(dllexport) UINT WINAPI CheckLegacyInstall(MSIHANDLE session) {
    const wchar_t* properties[] = {L"WIX_UPGRADE_DETECTED", L"DDG_SAME_VERSION", L"WIX_DOWNGRADE_DETECTED"};
    bool legacy = false, unidentified = false;
    for (const auto property : properties) {
        std::wstring products;
        if (!Property(session, property, products)) {
            unidentified = true;
            continue;
        }
        for (std::size_t start = 0; start < products.size();) {
            const auto end = products.find(L';', start);
            const auto code = products.substr(start, end - start);
            start = end == std::wstring::npos ? products.size() : end + 1;

            wchar_t empty[1]{};
            DWORD size = 0;
            if (MsiGetProductInfoW(code.c_str(), L"InstalledProductName", empty, &size) != ERROR_MORE_DATA) {
                unidentified = true;
                continue;
            }
            std::wstring name(++size, L'\0'); // Include the terminating NUL in the buffer capacity.
            if (MsiGetProductInfoW(code.c_str(), L"InstalledProductName", name.data(), &size) != ERROR_SUCCESS) {
                unidentified = true;
                continue;
            }
            name.resize(size);
            if (name == L"DDG Agents") legacy = true;
            else if (name != L"DDG") unidentified = true;
        }
    }
    if (legacy) {
        return Fail(session, L"Automatic upgrades from DDG Agents are no longer supported. Setup did not change "
                             L"existing product registration, files (%LOCALAPPDATA%\\Programs\\DDG Agents), PATH, or "
                             L"user state. Back up your DDG user data, uninstall DDG Agents from Windows Installed "
                             L"apps, then run the DDG MSI again.");
    }
    if (unidentified) {
        return Fail(session, L"Setup could not identify a related DDG installation. Setup did not change existing "
                             L"product registration, files, PATH, or user state. Check the installed DDG entries in "
                             L"Windows Installed apps and confirm which product is installed before retrying.");
    }
    return ERROR_SUCCESS;
}

extern "C" __declspec(dllexport) UINT WINAPI CheckFiles(MSIHANDLE session) {
    std::wstring target, local, level, allUsers, reboot, rm;
    if (!Property(session, L"INSTALLFOLDER", target, true) ||
        !Property(session, L"LocalAppDataFolder", local, true) || local.empty() ||
        !Property(session, L"ALLUSERS", allUsers) || !allUsers.empty() ||
        !Property(session, L"REBOOT", reboot) || reboot != L"ReallySuppress" ||
        !Property(session, L"MSIRESTARTMANAGERCONTROL", rm) || rm != L"DisableShutdown" ||
        !Property(session, L"UILevel", level) ||
        !Same(Normalize(target), Normalize(local) + L"\\Programs\\DDG")) {
        return Fail(session, L"DDG requires its default per-user installation folder and no-reboot settings.");
    }
    const auto directory = Normalize(target);
    if (MsiSetPropertyW(session, L"INSTALLFOLDER_WITHOUT_SLASH", directory.c_str()) != ERROR_SUCCESS)
        return ERROR_INSTALL_FAILURE;

    const wchar_t* files[] = {L"ddg.exe", L"ddg-host.exe", L"ddg-terminal-server.exe", L"ddg-native.exe"};
    for (;;) {
        std::wstring locked;
        for (const auto file : files) {
            if (InUse(directory + L"\\" + file)) locked += L"\n" + std::wstring(file);
        }
        if (locked.empty()) return ERROR_SUCCESS;
        const auto prompt = L"DDG setup cannot replace or remove files in use or inaccessible:" + locked +
                            L"\n\nClose these programs and drain active sessions (including the terminal holder), then retry. No programs will be stopped by setup.";
        if (wcstol(level.c_str(), nullptr, 10) < INSTALLUILEVEL_BASIC) return Fail(session, prompt);
        const int result = Message(session, static_cast<INSTALLMESSAGE>(INSTALLMESSAGE_ERROR | MB_RETRYCANCEL | MB_ICONWARNING), prompt);
        if (result != IDRETRY) return ERROR_INSTALL_USEREXIT;
    }
}

extern "C" __declspec(dllexport) UINT WINAPI SelectPath(MSIHANDLE session) {
    std::wstring directory, local, upgrade;
    if (!Property(session, L"INSTALLFOLDER_WITHOUT_SLASH", directory) || directory.empty() ||
        !Property(session, L"LocalAppDataFolder", local, true) ||
        !Property(session, L"WIX_UPGRADE_DETECTED", upgrade)) return ERROR_INSTALL_FAILURE;

    HKEY user{};
    if (RegOpenCurrentUser(KEY_READ, &user) != ERROR_SUCCESS) return Fail(session, L"Cannot read the user PATH.");
    DWORD marker = 0, size = sizeof(marker);
    HKEY components{};
    auto owner = RegOpenKeyExW(user, L"Software\\DotDotGod\\DDG\\Components", 0, KEY_QUERY_VALUE | KEY_WOW64_64KEY, &components);
    if (owner == ERROR_SUCCESS) {
        owner = RegGetValueW(components, nullptr, L"UserPath", RRF_RT_REG_DWORD, nullptr, &marker, &size);
        RegCloseKey(components);
    }
    const DWORD flags = RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ | RRF_NOEXPAND;
    DWORD type = 0;
    size = 0;
    auto status = RegGetValueW(user, L"Environment", L"Path", flags, &type, nullptr, &size);
    std::vector<wchar_t> raw(size / sizeof(wchar_t) + 1);
    if (status == ERROR_SUCCESS) {
        size = static_cast<DWORD>(raw.size() * sizeof(wchar_t));
        status = RegGetValueW(user, L"Environment", L"Path", flags, &type, raw.data(), &size);
    }
    RegCloseKey(user);
    if ((status != ERROR_SUCCESS && status != ERROR_FILE_NOT_FOUND) ||
        (!upgrade.empty() && owner != ERROR_SUCCESS && owner != ERROR_FILE_NOT_FOUND))
        return Fail(session, L"Cannot determine ownership of the user PATH entry.");

    const std::wstring path = raw.data();
    bool existing = false;
    for (size_t start = 0, end; start <= path.size(); start = end + 1) {
        end = path.find(L';', start);
        const auto rawEntry = path.substr(start, end - start);
        auto entry = Normalize(rawEntry);
        // An early major upgrade removes the old MSI's literal entry before adding the new one.
        const bool oldOwnsEntry = !upgrade.empty() && owner == ERROR_SUCCESS && marker == 1 && Same(rawEntry, directory);
        if (type == REG_EXPAND_SZ && !entry.empty()) {
            const std::wstring variable = L"%LOCALAPPDATA%";
            if (entry.size() >= variable.size() && Same(entry.substr(0, variable.size()), variable))
                entry.replace(0, variable.size(), Normalize(local));
            const DWORD n = ExpandEnvironmentStringsW(entry.c_str(), nullptr, 0);
            if (!n) return Fail(session, L"Cannot expand the user PATH entry.");
            std::wstring expanded(n, L'\0');
            const DWORD used = ExpandEnvironmentStringsW(entry.c_str(), expanded.data(), n);
            if (!used || used > n) return Fail(session, L"Cannot expand the user PATH entry.");
            expanded.resize(used - 1);
            entry = Normalize(expanded);
        }
        if (!oldOwnsEntry && Same(entry, directory)) existing = true;
        if (end == std::wstring::npos) break;
    }
    if (existing && MsiSetFeatureStateW(session, L"PathRegistration", INSTALLSTATE_ABSENT) != ERROR_SUCCESS)
        return Fail(session, L"Cannot preserve the existing user PATH entry.");
    return ERROR_SUCCESS;
}
#endif
