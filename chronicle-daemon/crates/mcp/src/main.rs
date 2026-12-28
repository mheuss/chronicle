//! chronicle-mcp: the MCP helper an AI assistant starts. It serves MCP over
//! stdin and stdout and reads through the daemon's `assist.sock`.

use std::process::ExitCode;

use chronicle_mcp::client::{Client, Token};
use chronicle_mcp::tools::Server;
use rmcp::ServiceExt;

/// The variable the assistant's server config sets.
const TOKEN_VAR: &str = "CHRONICLE_ASSIST_TOKEN";

fn main() -> ExitCode {
    let token = Token::from_value(std::env::var(TOKEN_VAR).ok());
    // SAFETY: this runs before the runtime is built. Nothing has started a
    // thread yet. No other thread can read the environment meanwhile.
    unsafe { std::env::remove_var(TOKEN_VAR) };
    let client = Client::from_env(token);
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return ExitCode::FAILURE;
    };
    let served = runtime.block_on(async {
        let running = Server::new(client)
            .serve(rmcp::transport::stdio())
            .await
            .ok()?;
        running.waiting().await.ok()
    });
    if served.is_some() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
