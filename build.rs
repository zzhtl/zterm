use std::{
    env,
    path::{Path, PathBuf},
};

fn sdk_include(build: &mut cc::Build, path: &Path, msvc: bool) {
    if msvc {
        build.include(path);
    } else {
        build.flag("-isystem").flag(path.as_os_str());
    }
}

fn main() {
    for file in ["native/bridge.h", "native/desktop.c", "native/clipboard.c"] {
        println!("cargo:rerun-if-changed={file}");
    }
    println!("cargo:rerun-if-env-changed=FREERDP_DIR");
    let mut c = cc::Build::new();
    c.files(["native/desktop.c", "native/clipboard.c"]);
    let msvc = c.get_compiler().is_like_msvc();
    c.std(if msvc { "c11" } else { "gnu11" });
    if env::var("TARGET").is_ok_and(|t| t.ends_with("windows-gnu")) {
        // MinGW toolchains without the optional C11 threads header use WinPR's native TLS.
        c.define("__STDC_NO_THREADS__", "1");
    }
    if let Some(prefix) = env::var_os("FREERDP_DIR").map(PathBuf::from) {
        for dir in ["include/freerdp3", "include/winpr3", "include"] {
            sdk_include(&mut c, &prefix.join(dir), msvc);
        }
        c.compile("zterm_rdp");
        println!(
            "cargo:rustc-link-search=native={}",
            prefix.join("lib").display()
        );
        for lib in ["freerdp-client3", "freerdp3", "winpr3"] {
            println!("cargo:rustc-link-lib={lib}");
        }
    } else {
        let sdk = pkg_config::Config::new()
            .atleast_version("3.9")
            .cargo_metadata(false)
            .probe("freerdp-client3")
            .expect(
                "Install the FreeRDP 3 client development SDK or set FREERDP_DIR (see README.md)",
            );
        for path in sdk.include_paths {
            sdk_include(&mut c, &path, msvc);
        }
        c.compile("zterm_rdp");
        pkg_config::probe_library("freerdp-client3").expect("FreeRDP linker flags");
    }
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux") {
        println!("cargo:rustc-link-arg=-Wl,-rpath,$ORIGIN/lib");
    }
}
