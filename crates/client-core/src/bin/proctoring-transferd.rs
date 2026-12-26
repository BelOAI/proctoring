#[cfg(unix)]
fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    use std::{env, path::PathBuf};
    let root = PathBuf::from(env::var("STATE_DIRECTORY")?);
    let socket = PathBuf::from(env::var("RUNTIME_DIRECTORY")?).join("transfer.sock");
    let quota = env::var("PROCTORING_TRANSFER_QUOTA_BYTES")
        .unwrap_or_else(|_| "21474836480".into())
        .parse()?;
    proctoring_client_core::upload::managed::serve(
        root,
        socket,
        env::var("PROCTORING_API_BASE")?,
        quota,
    )
}

#[cfg(not(unix))]
fn main() {
    eprintln!("Managed transfer requires a Unix socket");
    std::process::exit(1);
}
