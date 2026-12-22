#pragma once

#include <cstdio>
#include <cstring>
#include <dlfcn.h>
#include "include/capi/cef_app_capi.h"

static constexpr char kFramework[] = "Chromium Embedded Framework.framework";
static constexpr char kBinary[] = "Chromium Embedded Framework";

template<class Fn> bool bind(void* lib, const char* name, Fn& fn) {
    fn = reinterpret_cast<Fn>(dlsym(lib, name));
    if (!fn) fprintf(stderr, "ddg-cef: %s\n", dlerror());
    return fn != nullptr;
}

static bool check_abi(void* lib) {
    decltype(&cef_api_hash) hash;
    if (!bind(lib, "cef_api_hash", hash)) return false;
    const char* actual = hash(CEF_API_VERSION, 0);
    if (actual && strcmp(actual, CEF_API_HASH_PLATFORM) == 0) return true;
    fprintf(stderr, "ddg-cef: Chromium framework C API mismatch\n");
    return false;
}
