#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
fn main() {
    #[cfg(feature = "ci-installed-qualification")]
    {
        let args = std::env::args().skip(1).collect::<Vec<_>>();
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
