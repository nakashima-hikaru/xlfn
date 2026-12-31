// Minimal synthetic Excel C-API host for benchmarking real registered scalar exports.
// Deliberately no worksheet engine, COM application object, or asynchronous delivery.
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <chrono>
#include <cstddef>
#include <cstdint>
#include <iostream>
#include <map>
#include <mutex>
#include <stdexcept>
#include <string>
#include <vector>

struct Oper {
    union {
        double number;
        wchar_t* str;
        int integer;
        std::uint64_t padding[3];
    } val;
    std::uint32_t type;
};
static_assert(offsetof(Oper, type) == 24 && sizeof(Oper) == 32);
constexpr unsigned kNum = 1, kStr = 2, kBool = 4, kNil = 256, kInt = 2048;
struct Registration { std::wstring proc, type; double id; };
static std::map<std::wstring, Registration> registrations;
static std::mutex reg_mutex;
static std::wstring dll_path;
static std::vector<wchar_t> path_storage, version_storage{4, L'1', L'6', L'.', L'0'};
static HWND window = nullptr;
static HMODULE image = nullptr;
static std::map<int, std::wstring> events;
static double next_id = 1;

static unsigned kind(const Oper* o) { return o ? o->type & 0xfff : 0; }
static std::wstring str(const Oper* o) {
    return kind(o) == kStr && o->val.str ? std::wstring(o->val.str + 1, o->val.str[0]) : L"";
}
static double num(const Oper* o) {
    if (kind(o) == kNum) return o->val.number;
    if (kind(o) == kInt) return o->val.integer;
    return -1;
}
static void number(Oper* result, double value) {
    if (result) { result->type = kNum; result->val.number = value; }
}
static void integer(Oper* result, int value, unsigned type = kInt) {
    if (result) { result->type = type; result->val.integer = value; }
}
static void string(Oper* result, std::vector<wchar_t>& storage) {
    if (result) { result->type = kStr; result->val.str = storage.data(); }
}

// Excel C API callback signature used by Excel-DNA and XLCALL12.
extern "C" __declspec(dllexport) int WINAPI MdCallBack12(
    int function, int count, Oper** args, Oper* result) {
    if (result) { *result = {}; result->type = kNil; }
    switch (function) {
    case 0x4000: return 0; // xlFree: host strings have static lifetime
    case 0x4009: string(result, path_storage); return 0; // xlGetName
    case 0x4008: integer(result, static_cast<int>(reinterpret_cast<INT_PTR>(window))); return 0;
    case 0x4011: { // xlEventRegister: record calculation handlers, no events are fired
        // MSDN specifies procedure (string), event 1 or 2 (int), positive int result.
        if (count != 2 || !args || kind(args[1]) != kInt) return 8;
        auto proc = str(args[0]);
        int event = args[1]->val.integer;
        if (proc.empty() || (event != 1 && event != 2)) return 8;
        std::string ascii;
        for (auto ch : proc) {
            if (ch > 127) return 8;
            ascii.push_back(static_cast<char>(ch));
        }
        if (!image || !GetProcAddress(image, ascii.c_str())) return 8;
        std::lock_guard lock(reg_mutex);
        events[event] = proc;
        integer(result, 1);
        return 0;
    }
    case 0x4012: integer(result, 0, kBool); return 0; // xlRunningOnCluster
    case 149: { // xlfRegister
        if (count < 4 || !args) return 4;
        auto name = str(args[3]);
        auto proc = str(args[1]);
        auto type = str(args[2]);
        if (name.empty() || proc.empty() || type.empty()) return 8;
        std::lock_guard lock(reg_mutex);
        double id = next_id++;
        registrations[name] = {proc, type, id};
        number(result, id);
        return 0;
    }
    case 257: { // xlfEvaluate: only the synthetic host's registration namespace
        if (count != 1 || !args || kind(args[0]) != kStr) return 8;
        auto name = str(args[0]);
        std::lock_guard lock(reg_mutex);
        auto it = registrations.find(name);
        if (it == registrations.end()) integer(result, 29, 16); // #NAME?
        else number(result, it->second.id);
        return 0;
    }
    case 201: // xlfUnregister
    case 88:  // xlfSetName
    case 0x807a: // xlcMessage (status bar, no GUI processing)
        integer(result, 1, kBool); return 0;
    case 186: // xlfGetWorkspace
        if (count == 1 && num(args[0]) == 2) { string(result, version_storage); return 0; }
        break;
    default: break;
    }
    std::cerr << "unsupported Excel callback " << function << " (" << count << " args)\n";
    return 2; // invalid function; never claim success for an unknown API
}

using AutoOpen = short (WINAPI*)();
using AutoFree = void (WINAPI*)(Oper*);

static FARPROC resolve(HMODULE module, const std::wstring& name) {
    std::string ascii;
    for (auto ch : name) {
        if (ch > 127) return nullptr;
        ascii.push_back(static_cast<char>(ch));
    }
    return GetProcAddress(module, ascii.c_str());
}

template<class Call>
static void measure(const char* name, Call call) {
    constexpr int warm = 100000, iterations = 1000000;
    auto batch = [&](int n) {
        double sum = 0;
        for (int i = 0; i < n; ++i) sum += call(double(i & 1023));
        return sum;
    };
    auto expected = [](int n) {
        const int rem = n % 1024;
        return double(n / 1024) * (1023 * 1024 / 2) + rem * (rem - 1) / 2;
    };
    for (int i = 0; i < 1024; ++i) {
        if (call(double(i)) != double(i)) throw std::runtime_error("invalid scalar result");
    }
    if (batch(warm) != expected(warm)) throw std::runtime_error("invalid warmup checksum");
    std::cout << name;
    for (int i = 0; i < 11; ++i) {
        auto start = std::chrono::steady_clock::now();
        auto sum = batch(iterations);
        auto elapsed = std::chrono::duration<double, std::nano>(
            std::chrono::steady_clock::now() - start).count();
        if (sum != expected(iterations)) throw std::runtime_error("invalid scalar checksum");
        std::cout << "," << elapsed / iterations;
    }
    std::cout << std::endl;
}

int wmain(int argc, wchar_t** argv) {
    if (argc != 2) return 2;
    try {
        dll_path = argv[1];
        path_storage.push_back(static_cast<wchar_t>(dll_path.size()));
        path_storage.insert(path_storage.end(), dll_path.begin(), dll_path.end());
        window = CreateWindowExW(0, L"STATIC", L"Minimal XLL benchmark host",
            WS_OVERLAPPED, 0, 0, 1, 1, nullptr, nullptr, GetModuleHandleW(nullptr), nullptr);
        if (!window) throw std::runtime_error("cannot create hidden host window");
        auto module = LoadLibraryExW(dll_path.c_str(), nullptr, 0x1100);
        if (!module) throw std::runtime_error("cannot load actual XLL: " + std::to_string(GetLastError()));
        image = module;
        auto open = reinterpret_cast<AutoOpen>(GetProcAddress(module, "xlAutoOpen"));
        if (!open || open() != 1) throw std::runtime_error("xlAutoOpen failed");
        if (!registrations.contains(L"BENCH.ID")) throw std::runtime_error("BENCH.ID not registered");
        const auto& reg = registrations.at(L"BENCH.ID");
        std::wstring sig = reg.type.substr(0, reg.type.find_first_of(L"!#$&"));
        std::wcerr << L"BENCH.ID registered as " << reg.proc << L" type " << reg.type << L"\n";
        auto fn = resolve(module, reg.proc);
        if (!fn) throw std::runtime_error("registered export absent");
        auto free = reinterpret_cast<AutoFree>(GetProcAddress(module, "xlAutoFree12"));
        auto read = [free](Oper* out) {
            if (kind(out) != kNum) throw std::runtime_error("not a numeric scalar result");
            double value = out->val.number;
            if (out->type & 0x4000) {
                if (!free) throw std::runtime_error("missing xlAutoFree12");
                free(out);
            }
            return value;
        };
        // Dispatch only known, registration-confirmed signatures, not guessed ABI.
        if (sig == L"QE") {
            auto f = reinterpret_cast<Oper* (WINAPI*)(double*)>(fn);
            measure("BENCH.ID", [&](double v) { return read(f(&v)); });
        } else if (sig == L"QB") {
            auto f = reinterpret_cast<Oper* (WINAPI*)(double)>(fn);
            measure("BENCH.ID", [&](double v) { return read(f(v)); });
        } else if (sig == L"BB") {
            auto f = reinterpret_cast<double (WINAPI*)(double)>(fn);
            measure("BENCH.ID", [&](double v) { return f(v); });
        } else if (sig == L"EE") {
            auto f = reinterpret_cast<double* (WINAPI*)(double*)>(fn);
            measure("BENCH.ID", [&](double v) { auto out = f(&v); if (!out) throw std::runtime_error("null result"); return *out; });
        } else throw std::runtime_error("unsupported registered scalar ABI");
        // Fresh process per sample set. xlAutoClose/COM cleanup not benchmarked.
        std::cout.flush();
        ExitProcess(0);
    } catch (const std::exception& error) {
        std::cerr << error.what() << "\n";
        return 1;
    }
}
