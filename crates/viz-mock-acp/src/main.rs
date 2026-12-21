//! Dev-only schema-typed ACP harness for viz's black-box and UI tests.

mod config;
mod forms;
mod rpc;
mod scenarios;
mod session;
mod steer;
mod tools;
mod triggers;

fn main() {
    let config = config::MockConfig::from_env_and_args();
    if config.ignore_sigterm {
        ignore_sigterm();
    }
    if let Some(path) = &config.pid_file
        && let Err(error) = std::fs::write(path, format!("{}\n", std::process::id()))
    {
        eprintln!(
            "viz-mock-acp: could not write pid file {}: {error}",
            path.display()
        );
        std::process::exit(1);
    }
    let mut connection = rpc::Connection::stdio();
    let mut server = session::Server::new(config);
    std::process::exit(server.run(&mut connection));
}

#[cfg(unix)]
#[expect(
    unsafe_code,
    reason = "the mock harness must ignore SIGTERM to prove forced SIGKILL teardown"
)]
fn ignore_sigterm() {
    // SAFETY: SIGTERM and SIG_IGN are valid constants, and this runs on the
    // single-threaded main thread before any ACP handling starts.
    unsafe {
        let _previous = libc::signal(libc::SIGTERM, libc::SIG_IGN);
    }
}

#[cfg(not(unix))]
fn ignore_sigterm() {}
