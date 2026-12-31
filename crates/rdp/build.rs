fn main() {
    println!("cargo:rerun-if-changed=src/avc.c");
    let mut build = cc::Build::new();
    for name in ["libavcodec", "libavutil", "libswscale", "libva", "libdrm"] {
        build.includes(pkg_config::probe_library(name).unwrap().include_paths);
    }
    build
        .opt_level(2)
        .file("src/avc.c")
        .compile("winnerboard_avc");
}
