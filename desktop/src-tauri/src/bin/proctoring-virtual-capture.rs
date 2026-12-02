fn main() {
    if let Err(error) = run() {
        eprintln!("virtual capture CI failed: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let mut duration = None;
    let mut interval = None;
    let mut source_scope = None;
    let mut source_sha = None;
    let mut json_report = None;
    let mut junit_report = None;
    let mut args = std::env::args().skip(1);
    while let Some(flag) = args.next() {
        let value = args
            .next()
            .ok_or_else(|| format!("missing value for {flag}"))?;
        match flag.as_str() {
            "--duration-seconds" => {
                duration = Some(
                    value
                        .parse::<u64>()
                        .map_err(|_| "duration must be an integer".to_owned())?,
                )
            }
            "--interval-seconds" => {
                interval = Some(
                    value
                        .parse::<u64>()
                        .map_err(|_| "interval must be an integer".to_owned())?,
                )
            }
            "--source-scope" => source_scope = Some(value),
            "--source-sha" => source_sha = Some(value),
            "--json-report" => json_report = Some(value.into()),
            "--junit-report" => junit_report = Some(value.into()),
            "--help" | "-h" => {
                println!("Usage: proctoring-virtual-capture --source-scope virtualized-ci-only --source-sha SHA --duration-seconds N --interval-seconds N --json-report PATH --junit-report PATH");
                return Ok(());
            }
            _ => return Err(format!("unknown argument {flag}")),
        }
    }
    let report = proctoring_desktop_lib::virtual_capture::run_ci(
        duration.ok_or("--duration-seconds is required")?,
        interval.ok_or("--interval-seconds is required")?,
        &source_scope.ok_or("--source-scope is required")?,
        &source_sha.ok_or("--source-sha is required")?,
    )?;
    proctoring_desktop_lib::virtual_capture::write_reports(
        &report,
        json_report.ok_or("--json-report is required")?,
        junit_report.ok_or("--junit-report is required")?,
    )?;
    if report.status != "passed" {
        return Err(
            "required source-derived media/playback stages were not attempted; report is blocked"
                .into(),
        );
    }
    Ok(())
}
