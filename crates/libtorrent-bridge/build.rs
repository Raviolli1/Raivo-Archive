use std::env;
use std::fs;
use std::path::{Path, PathBuf};

fn main() {
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os == "windows" {
        build_windows();
    } else {
        build_unix();
    }

    println!("cargo:rerun-if-changed=src/ffi.rs");
    println!("cargo:rerun-if-changed=cpp/bridge.hpp");
    println!("cargo:rerun-if-changed=cpp/bridge.cpp");
    println!("cargo:rerun-if-env-changed=LIBTORRENT_INCLUDE_DIR");
    println!("cargo:rerun-if-env-changed=LIBTORRENT_LIB_DIR");
    println!("cargo:rerun-if-env-changed=LIBTORRENT_SHARED");
    println!("cargo:rerun-if-env-changed=BOOST_INCLUDE_DIR");
    println!("cargo:rerun-if-env-changed=OPENSSL_INCLUDE_DIR");
    println!("cargo:rerun-if-env-changed=VCPKG_ROOT");
    println!("cargo:rerun-if-env-changed=VCPKG_DEFAULT_TRIPLET");
}

#[cfg(not(target_os = "windows"))]
fn build_unix() {
    let lt = pkg_config::Config::new()
        .atleast_version("2.0")
        .probe("libtorrent-rasterbar")
        .expect(
            "libtorrent-rasterbar >= 2.0 not found via pkg-config; install libtorrent-rasterbar-dev (Linux) or `brew install libtorrent-rasterbar` (macOS)",
        );

    let mut build = cxx_build::bridge("src/ffi.rs");
    build
        .file("cpp/bridge.cpp")
        .include("cpp")
        .flag_if_supported("-std=c++17")
        .flag_if_supported("-fexceptions")
        .flag_if_supported("-Wno-deprecated-declarations");

    for inc in &lt.include_paths {
        build.include(inc);
    }
    for env_key in ["LIBTORRENT_INCLUDE_DIR", "BOOST_INCLUDE_DIR", "OPENSSL_INCLUDE_DIR"] {
        if let Ok(dir) = env::var(env_key) {
            if !dir.trim().is_empty() {
                build.include(dir);
            }
        }
    }
    // On macOS, Homebrew keeps Boost / OpenSSL headers under /opt/homebrew or /usr/local,
    // which Apple Clang does not include by default unless passed explicitly.
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        for candidate in [
            "/opt/homebrew/opt/boost/include",
            "/opt/homebrew/include",
            "/usr/local/opt/boost/include",
            "/usr/local/include",
        ] {
            let p = Path::new(candidate);
            if p.join("boost").join("asio").join("ip").join("address.hpp").is_file() {
                build.include(p);
                break;
            }
        }
    }
    for (key, val) in &lt.defines {
        match val {
            Some(v) => build.define(key, v.as_str()),
            None => build.define(key, None),
        };
    }

    build.compile("libtorrent_bridge_cpp");
}

#[cfg(target_os = "windows")]
fn build_unix() {
    unreachable!("build_unix should not run on Windows hosts targeting Windows");
}

fn build_windows() {
    let (include_dir, lib_dir) = resolve_windows_libtorrent_dirs();

    let mut build = cxx_build::bridge("src/ffi.rs");
    build
        .file("cpp/bridge.cpp")
        .include("cpp")
        .include(&include_dir)
        .flag_if_supported("/std:c++17")
        .flag_if_supported("/EHsc")
        .flag_if_supported("/bigobj")
        .flag_if_supported("/wd4996")
        .define("WIN32_LEAN_AND_MEAN", None)
        .define("NOMINMAX", None)
        .define("_WIN32_WINNT", "0x0A00")
        .define("BOOST_ALL_NO_LIB", None);

    // Parse exact ABI defines emitted by vcpkg's libtorrent-rasterbar.pc when present.
    // Note: modern vcpkg ports (libtorrent 2.1+) patch `include/libtorrent/config.hpp` directly
    // with TORRENT_USE_OPENSSL / TORRENT_ABI_VERSION / TORRENT_USE_RTC; avoid clobbering those.
    let pc_defines = parse_pc_defines(&lib_dir.join("pkgconfig").join("libtorrent-rasterbar.pc"));
    let config_hpp = fs::read_to_string(include_dir.join("libtorrent").join("config.hpp"))
        .unwrap_or_default();
    if !pc_defines.is_empty() {
        for (key, val) in &pc_defines {
            match val {
                Some(v) => build.define(key, v.as_str()),
                None => build.define(key, None),
            };
        }
    } else if !config_hpp.contains("TORRENT_USE_LIBCRYPTO") {
        build
            .define("TORRENT_USE_OPENSSL", None)
            .define("TORRENT_USE_LIBCRYPTO", None)
            .define("TORRENT_SSL_PEERS", None)
            .define("TORRENT_USE_I2P", "1");
        if env::var("LIBTORRENT_SHARED").as_deref() == Ok("1") {
            build.define("TORRENT_LINKING_SHARED", None);
        }
    }

    build.compile("libtorrent_bridge_cpp");

    println!("cargo:rustc-link-search=native={}", lib_dir.display());

    // Auto-detect libtorrent static/import library name in lib_dir
    let lt_lib_name = if lib_dir.join("torrent-rasterbar.lib").is_file() {
        "torrent-rasterbar"
    } else if lib_dir.join("libtorrent-rasterbar.lib").is_file() {
        "libtorrent-rasterbar"
    } else if lib_dir.join("libtorrent.lib").is_file() {
        "libtorrent"
    } else {
        "torrent-rasterbar"
    };
    println!("cargo:rustc-link-lib={lt_lib_name}");

    // Link optional WebTorrent/WebRTC dependencies if built into libtorrent (default vcpkg feature)
    for opt_lib in ["datachannel", "juice", "usrsctp", "srtp2"] {
        if lib_dir.join(format!("{opt_lib}.lib")).is_file() {
            println!("cargo:rustc-link-lib={opt_lib}");
        }
    }

    if lib_dir.join("libssl.lib").is_file() {
        println!("cargo:rustc-link-lib=libssl");
    } else if lib_dir.join("ssl.lib").is_file() {
        println!("cargo:rustc-link-lib=ssl");
    }
    if lib_dir.join("libcrypto.lib").is_file() {
        println!("cargo:rustc-link-lib=libcrypto");
    } else if lib_dir.join("crypto.lib").is_file() {
        println!("cargo:rustc-link-lib=crypto");
    }

    // Link all compiled Boost static/import libraries present in vcpkg's lib dir
    // (handles both `boost_*` and static `libboost_*` naming conventions across Boost versions).
    if let Ok(entries) = fs::read_dir(&lib_dir) {
        let mut boost_libs = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("lib") {
                if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                    let low = stem.to_ascii_lowercase();
                    let trimmed = low.strip_prefix("lib").unwrap_or(&low);
                    if trimmed.starts_with("boost_") {
                        boost_libs.push(stem.to_owned());
                    }
                }
            }
        }
        boost_libs.sort();
        for lib in boost_libs {
            println!("cargo:rustc-link-lib={lib}");
        }
    }

    // Standard Windows networking, crypto, and runtime libraries needed by Boost.Asio + OpenSSL + libtorrent
    for sys_lib in [
        "ws2_32",
        "iphlpapi",
        "crypt32",
        "ncrypt",
        "mswsock",
        "bcrypt",
        "advapi32",
        "user32",
        "dbghelp",
        "powrprof",
        "secur32",
        "gdi32",
        "ole32",
    ] {
        println!("cargo:rustc-link-lib={sys_lib}");
    }
}

fn parse_pc_defines(pc_path: &Path) -> Vec<(String, Option<String>)> {
    let Ok(content) = fs::read_to_string(pc_path) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("Cflags:") {
            for token in rest.split_whitespace() {
                if let Some(def) = token.strip_prefix("-D").or_else(|| token.strip_prefix("/D")) {
                    if let Some((k, v)) = def.split_once('=') {
                        out.push((k.to_owned(), Some(v.to_owned())));
                    } else if !def.is_empty() {
                        out.push((def.to_owned(), None));
                    }
                }
            }
        }
    }
    out
}

fn resolve_windows_libtorrent_dirs() -> (PathBuf, PathBuf) {
    if let (Ok(inc), Ok(lib)) = (
        env::var("LIBTORRENT_INCLUDE_DIR"),
        env::var("LIBTORRENT_LIB_DIR"),
    ) {
        return (PathBuf::from(inc), PathBuf::from(lib));
    }

    let vcpkg_root = env::var("VCPKG_ROOT")
        .or_else(|_| env::var("VCPKG_INSTALLATION_ROOT"))
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(r"C:\vcpkg"));

    let mut candidate_triplets = Vec::new();
    if let Ok(t) = env::var("VCPKG_DEFAULT_TRIPLET") {
        candidate_triplets.push(t);
    }
    candidate_triplets.push("x64-windows-static-md-rel".to_owned());
    candidate_triplets.push("x64-windows-static-md".to_owned());
    candidate_triplets.push("x64-windows".to_owned());

    for triplet in &candidate_triplets {
        let base = vcpkg_root.join("installed").join(triplet);
        let inc = base.join("include");
        let lib = base.join("lib");
        if inc.join("libtorrent").join("session.hpp").is_file() && lib.is_dir() {
            return (inc, lib);
        }
    }

    panic!(
        "libtorrent-rasterbar >= 2.0 headers/libs not found for Windows. \
         Install via `vcpkg install libtorrent[core]:x64-windows-static-md` and set \
         VCPKG_ROOT or LIBTORRENT_INCLUDE_DIR + LIBTORRENT_LIB_DIR."
    );
}
