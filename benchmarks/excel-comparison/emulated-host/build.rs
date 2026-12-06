// XLLs resolve Excel's callbacks with GetProcAddress(GetModuleHandle(NULL), ...),
// so the host executable must export the same entry points as EXCEL.EXE.
const EXPORTS: [&str; 3] = ["MdCallBack12", "MdCallBack", "LPenHelper"];

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        for name in EXPORTS {
            println!("cargo:rustc-link-arg-bins=/EXPORT:{name}");
        }
    }
}
