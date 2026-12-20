fn main() {
    let lt = pkg_config::Config::new()
        .atleast_version("2.0")
        .probe("libtorrent-rasterbar")
        .expect(
            "libtorrent-rasterbar >= 2.0 not found via pkg-config; install libtorrent-rasterbar-dev",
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
    for (key, val) in &lt.defines {
        match val {
            Some(v) => build.define(key, v.as_str()),
            None => build.define(key, None),
        };
    }

    build.compile("libtorrent_bridge_cpp");

    println!("cargo:rerun-if-changed=src/ffi.rs");
    println!("cargo:rerun-if-changed=cpp/bridge.hpp");
    println!("cargo:rerun-if-changed=cpp/bridge.cpp");
}
