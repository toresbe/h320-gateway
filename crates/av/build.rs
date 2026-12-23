//! Compiles the C shim against the installed libav headers.

fn main() {
    println!("cargo:rerun-if-changed=src/shim.c");
    let mut cc = cc::Build::new();
    cc.file("src/shim.c").warnings(true).extra_warnings(true);
    for lib in ["libavcodec", "libswscale", "libavutil"] {
        match pkg_config::probe_library(lib) {
            Ok(l) => {
                cc.includes(l.include_paths);
            }
            Err(e) => panic!(
                "{lib} not found: {e}\n\n\
                 Install the FFmpeg development files:\n\
                 \x20 Debian, Ubuntu: apt install libavcodec-dev libswscale-dev libavutil-dev\n\
                 \x20 Fedora:         dnf install ffmpeg-devel (from RPM Fusion)\n\
                 \x20 Arch:           pacman -S ffmpeg\n\
                 or build without the transcoder: --no-default-features\n"
            ),
        }
    }
    cc.compile("h320av");
}
