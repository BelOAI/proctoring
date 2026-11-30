fn main() {
    // FIXME: It would be nice to run this only when tests are run.
    println!("cargo:rerun-if-changed=tests/pod.c");
    println!("cargo:rerun-if-changed=compat/video_raw_flags.c");
    println!("cargo:rustc-check-cfg=cfg(spa_video_raw_has_flags)");

    let libs = system_deps::Config::new()
        .probe()
        .expect("Cannot find libspa");
    let libspa = libs.get_by_name("libspa").unwrap();

    // `spa_video_info_raw.flags` was added after the SPA version shipped by
    // Ubuntu 22.04. Probe the actual headers instead of inferring the C struct
    // layout from the distro release or PipeWire runtime version.
    let mut probe = cc::Build::new();
    probe
        .file("compat/video_raw_flags.c")
        .includes(libs.all_include_paths());
    let has_video_flags = probe
        .get_compiler()
        .to_command()
        .arg("-fsyntax-only")
        .arg("compat/video_raw_flags.c")
        .output()
        .is_ok_and(|output| output.status.success());
    if has_video_flags {
        println!("cargo:rustc-cfg=spa_video_raw_has_flags");
    }

    cc::Build::new()
        .file("tests/pod.c")
        .flag("-Wno-missing-field-initializers")
        .includes(&libspa.include_paths)
        .compile("pod");
}
