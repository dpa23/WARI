use std::process::ExitCode;

#[tokio::main]
async fn main() -> ExitCode {
    // stdout es el canal ACP: los logs van siempre a stderr.
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        #[cfg(unix)]
        Some("__guard") => ExitCode::from(wari::proc::guard::run(&args[1..]).clamp(0, 255) as u8),
        Some("acp") => {
            let echo = args.iter().any(|a| a == "--echo");
            let r = if echo {
                wari::acp_north::echo::serve(agent_client_protocol::Stdio::new()).await
            } else {
                wari::acp_north::run_stdio().await
            };
            match r {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("wari acp: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        Some("mcp") => {
            // stdout es el canal MCP: nada más puede escribirse ahí.
            let addr = std::env::var(wari::mcp::ADDR_ENV)
                .ok()
                .filter(|v| !v.is_empty());
            let token = std::env::var(wari::mcp::TOKEN_ENV)
                .ok()
                .filter(|v| !v.is_empty());
            let (Some(addr), Some(token)) = (addr, token) else {
                eprintln!(
                    "wari mcp: faltan {} o {}",
                    wari::mcp::ADDR_ENV,
                    wari::mcp::TOKEN_ENV
                );
                return ExitCode::from(2);
            };
            match wari::mcp::bridge::run(&addr, &token).await {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("wari mcp: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        Some("--version") | Some("-V") => {
            println!("wari {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        _ => {
            eprintln!("uso: wari acp [--echo] | wari mcp | wari --version");
            ExitCode::from(2)
        }
    }
}
