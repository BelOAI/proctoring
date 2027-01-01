#![cfg_attr(
    all(not(debug_assertions), not(feature = "ci-installed-qualification")),
    windows_subsystem = "windows"
)]
#[cfg(all(
    target_os = "linux",
    feature = "ci-updater-qualification",
    debug_assertions
))]
mod updater_probe;

fn main() {
    if std::env::args_os()
        .skip(1)
        .eq([std::ffi::OsString::from("--livekit-licenses")])
    {
        print!(
            "{}\n{}\n{}",
            include_str!("../../native/vendor/realtime/LIVEKIT-NOTICE"),
            include_str!("../../native/vendor/realtime/LIVEKIT-LICENSE"),
            include_str!("../../native/vendor/realtime/PBJSON-LICENSE")
        );
        return;
    }
    // Carry the upstream notice in every installer and standalone executable.
    if std::env::args_os()
        .skip(1)
        .eq([std::ffi::OsString::from("--single-instance-license")])
    {
        print!("{}", include_str!("single_instance/LICENSE_MIT"));
        return;
    }

    #[cfg(all(
        target_os = "linux",
        feature = "ci-updater-qualification",
        debug_assertions
    ))]
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--ci-updater-lifecycle"))
    {
        updater_probe::run();
        return;
    }
    #[cfg(feature = "ci-installed-qualification")]
    {
        if let Some(path) = std::env::var_os("PROCTORING_E2E_PANIC_LOG") {
            let hook = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |info| {
                let _ = std::fs::write(
                    &path,
                    format!("{info}\n{}\n", std::backtrace::Backtrace::force_capture()),
                );
                hook(info);
            }));
        }
        let args = std::env::args().skip(1).collect::<Vec<_>>();
        if let [command, phase, profile] = args.as_slice() {
            if command == "--internal-demo-recovery" {
                if let Err(error) =
                    proctoring_desktop_lib::demo_recovery::run(phase, std::path::Path::new(profile))
                {
                    eprintln!("demo recovery failed: {error}");
                    std::process::exit(1);
                }
                return;
            }
        }
        if args
            .first()
            .is_some_and(|arg| arg == "--internal-crash-child")
        {
            if args.len() != 6 {
                eprintln!(
                    "internal crash child expected scenario, journal, media, session, and object"
                );
                std::process::exit(2);
            }
            let result = proctoring_desktop_lib::virtual_capture::run_crash_child(
                &args[1],
                std::path::Path::new(&args[2]),
                std::path::Path::new(&args[3]),
                args[4].parse().expect("valid internal session UUID"),
                args[5].parse().expect("valid internal object UUID"),
            );
            if let Err(error) = result {
                eprintln!("virtual qualification child failed: {error}");
                std::process::exit(1);
            }
            return;
        }
    }
    proctoring_desktop_lib::run();
}
