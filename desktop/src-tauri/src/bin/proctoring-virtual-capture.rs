fn main() {
    if let Err(error) = run() {
        eprintln!("virtual capture CI failed: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let raw_args = std::env::args().skip(1).collect::<Vec<_>>();
    if raw_args
        .first()
        .is_some_and(|arg| arg == "--internal-crash-child")
    {
        if raw_args.len() != 6 {
            return Err(
                "internal crash child expected scenario, journal, media, session, and object"
                    .into(),
            );
        }
        let session_id = raw_args[4]
            .parse()
            .map_err(|error| format!("invalid crash child session ID: {error}"))?;
        let object_id = raw_args[5]
            .parse()
            .map_err(|error| format!("invalid crash child object ID: {error}"))?;
        return proctoring_desktop_lib::virtual_capture::run_crash_child(
            &raw_args[1],
            std::path::Path::new(&raw_args[2]),
            std::path::Path::new(&raw_args[3]),
            session_id,
            object_id,
        );
    }
    let mut duration = None;
    let mut interval = None;
    let mut source_scope = None;
    let mut source_sha = None;
    let mut json_report = None;
    let mut junit_report = None;
    let mut test_api_upstream = None;
    let mut session_id = None;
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
            "--test-api-upstream" => test_api_upstream = Some(value),
            "--session-id" => {
                session_id = Some(
                    value
                        .parse()
                        .map_err(|_| "session ID must be a UUID".to_owned())?,
                )
            }
            "--help" | "-h" => {
                println!("Usage: proctoring-virtual-capture --source-scope virtualized-ci-only --source-sha SHA --duration-seconds N --interval-seconds N --json-report PATH --junit-report PATH [--test-api-upstream http://server:8080 --session-id UUID]");
                return Ok(());
            }
            _ => return Err(format!("unknown argument {flag}")),
        }
    }
    let duration = duration.ok_or("--duration-seconds is required")?;
    let interval = interval.ok_or("--interval-seconds is required")?;
    let source_scope = source_scope.ok_or("--source-scope is required")?;
    let source_sha = source_sha.ok_or("--source-sha is required")?;
    let report = match (test_api_upstream, session_id) {
        (Some(upstream), Some(session_id)) => {
            let credential = std::env::var("PROCTORING_VIRTUAL_SESSION_CREDENTIAL")
                .map_err(|_| "external mode requires PROCTORING_VIRTUAL_SESSION_CREDENTIAL")?;
            proctoring_desktop_lib::virtual_capture::run_ci_against_server(
                duration,
                interval,
                &source_scope,
                &source_sha,
                session_id,
                credential,
                &upstream,
            )?
        }
        (None, None) => proctoring_desktop_lib::virtual_capture::run_ci(
            duration,
            interval,
            &source_scope,
            &source_sha,
        )?,
        _ => return Err("external mode requires both --test-api-upstream and --session-id".into()),
    };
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
