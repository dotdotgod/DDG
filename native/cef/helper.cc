#include "cef_library.h"
#include "include/cef_sandbox_mac.h"
#include <filesystem>
#include <mach-o/dyld.h>
#include <stdlib.h>

int main(int argc, char** argv) {
    char path[PATH_MAX];
    uint32_t size = sizeof(path);
    if (_NSGetExecutablePath(path, &size) != 0) return 1;
    const auto framework = (std::filesystem::path(path).parent_path() /
                            "../../.." / kFramework).lexically_normal();
    constexpr int flags = RTLD_NOW | RTLD_LOCAL | RTLD_FIRST;
    void* sandbox = dlopen((framework / "Libraries/libcef_sandbox.dylib").c_str(), flags);
    if (!sandbox) { fprintf(stderr, "ddg-cef helper: %s\n", dlerror()); return 1; }
    decltype(&cef_sandbox_initialize) init;
    decltype(&cef_sandbox_destroy) destroy;
    if (!bind(sandbox, "cef_sandbox_initialize", init) ||
        !bind(sandbox, "cef_sandbox_destroy", destroy)) return 1;
    void* context = init(argc, argv);
    if (!context) { fprintf(stderr, "ddg-cef helper: sandbox initialization failed\n"); return 1; }

    // Chromium's sandbox must be active before the framework is loaded.
    void* lib = dlopen((framework / kBinary).c_str(), flags);
    decltype(&cef_execute_process) execute;
    int status = 1;
    if (!lib) fprintf(stderr, "ddg-cef helper: %s\n", dlerror());
    else if (check_abi(lib) && bind(lib, "cef_execute_process", execute)) {
        cef_main_args_t args{argc, argv};
        const int result = execute(&args, nullptr, nullptr);
        if (result >= 0) status = result;
    }
    destroy(context);
    return status;
}
