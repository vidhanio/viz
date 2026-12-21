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
    let mut connection = rpc::Connection::stdio();
    let mut server = session::Server::new(config);
    std::process::exit(server.run(&mut connection));
}
