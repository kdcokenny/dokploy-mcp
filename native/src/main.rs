mod api;
mod config;
mod protocol;
mod redact;
mod schema;
mod tool;

use std::io::{self, BufReader, BufWriter};
#[cfg(not(windows))]
use std::path::PathBuf;
#[cfg(not(windows))]
use std::process::Command;

use config::Config;
use protocol::Server;

fn main() {
    let arguments = std::env::args().skip(1).collect::<Vec<_>>();
    if arguments
        .iter()
        .any(|argument| argument == "--version" || argument == "-V")
    {
        println!("{}", env!("DOKPLOY_PACKAGE_VERSION"));
        return;
    }

    if should_launch_node(&arguments) {
        if let Err(error) = launch_node(&arguments) {
            eprintln!("dokploy-mcp: {error}");
            std::process::exit(1);
        }
        return;
    }

    if let Err(error) = run_stdio() {
        eprintln!("dokploy-mcp: {error}");
        std::process::exit(1);
    }
}

fn run_stdio() -> Result<(), String> {
    let config = Config::from_env()?;
    let mut server = Server::new(config)?;
    let stdin = io::stdin();
    let stdout = io::stdout();
    let input = BufReader::new(stdin.lock());
    let mut output = BufWriter::with_capacity(64 * 1024, stdout);
    server.run(input, &mut output)
}

fn should_launch_node(arguments: &[String]) -> bool {
    arguments
        .iter()
        .any(|argument| argument == "--http" || argument == "--sse")
        || std::env::var("MCP_TRANSPORT")
            .ok()
            .is_some_and(|transport| {
                matches!(transport.to_ascii_lowercase().as_str(), "http" | "sse")
            })
        || std::env::var("DOKPLOY_STDIO_MODE")
            .ok()
            .is_some_and(|mode| mode.eq_ignore_ascii_case("sdk"))
}

fn launch_node(arguments: &[String]) -> Result<(), String> {
    #[cfg(windows)]
    {
        let _ = arguments;
        return Err(
            "HTTP/SSE and SDK compatibility modes on Windows must use the generic dokploy-mcp command"
                .to_string(),
        );
    }

    #[cfg(not(windows))]
    let mut command = {
        let entrypoint = find_node_entrypoint()?;
        let node = std::env::var("NODE").unwrap_or_else(|_| "node".to_string());
        let mut command = Command::new(node);
        command.arg(entrypoint).args(arguments);
        command
    };

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let error = command.exec();
        Err(format!(
            "Failed to execute Node compatibility server: {error}"
        ))
    }

    #[cfg(all(not(unix), not(windows)))]
    {
        let status = command
            .status()
            .map_err(|error| format!("Failed to start Node compatibility server: {error}"))?;
        if status.success() {
            Ok(())
        } else {
            Err(format!(
                "Node compatibility server exited with status {status}"
            ))
        }
    }
}

#[cfg(not(windows))]
fn find_node_entrypoint() -> Result<PathBuf, String> {
    let executable = std::env::current_exe()
        .map_err(|error| format!("Could not locate native executable: {error}"))?;
    for ancestor in executable.ancestors().skip(1).take(5) {
        let candidate = ancestor.join("build").join("index.js");
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    Err("Could not locate build/index.js for HTTP/SSE or SDK compatibility mode".to_string())
}
