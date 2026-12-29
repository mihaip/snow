fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("emscripten") {
        return;
    }

    // Both binaries are loaded as ES modules.
    println!("cargo:rustc-link-arg-bins=-sMODULARIZE");
    println!("cargo:rustc-link-arg-bins=-sEXPORT_ES6");

    // Emulator core build flags
    println!("cargo:rerun-if-changed=src/js_api/exports.js");
    for flag in [
        "-sSTACK_SIZE=16mb",
        "-sINITIAL_HEAP=512mb", // 128 MB RAM x 4 overhead
        "-sEXIT_RUNTIME=1",
        "-sEXPORT_NAME=emulator",
        "-sEXPORTED_RUNTIME_METHODS=['FS','HEAPU8']",
        "-sENVIRONMENT=worker",
        "-gsource-map",
        "-g2",
        "-L./frontend_im/src",
        "--js-library=./frontend_im/src/js_api/exports.js",
    ] {
        println!("cargo:rustc-link-arg-bin=snow={flag}");
    }

    let profile = std::env::var("PROFILE").unwrap();
    if profile == "debug" {
        println!("cargo:rustc-link-arg-bin=snow=-sASSERTIONS=2");
        println!("cargo:rustc-link-arg-bin=snow=-sSTACK_OVERFLOW_CHECK=2");
    }

    // Disassembler build flags
    if profile == "release" {
        println!("cargo:rustc-link-arg-bin=disasm=-Oz");
    }
    for flag in [
        "-sENVIRONMENT=web,worker",
        "-sFILESYSTEM=0",
        "-sALLOW_MEMORY_GROWTH",
        "-sEXPORTED_FUNCTIONS=_malloc,_free,_disassemble,_free_disassembly,_index_disassembly,_free_disassembly_index",
        "-sEXPORTED_RUNTIME_METHODS=HEAPU8,UTF8ToString",
    ] {
        println!("cargo:rustc-link-arg-bin=disasm={flag}");
    }
}
