use std::io;
use std::path::PathBuf;
use std::process;

use orquestador_personal_mcp::mcp::server::McpServer;

fn parse_allowed_roots(args: &[String]) -> Result<Vec<PathBuf>, String> {
    let mut roots = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--allowed-root" {
            let Some(val) = args.get(i + 1) else {
                return Err("missing value after --allowed-root".to_string());
            };
            roots.push(PathBuf::from(val));
            i += 2;
        } else {
            return Err(format!("unknown argument: {}", args[i]));
        }
    }

    if roots.is_empty() {
        return Err("at least one --allowed-root <path> is required".to_string());
    }
    Ok(roots)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let allowed_roots = match parse_allowed_roots(&args) {
        Ok(roots) => roots,
        Err(msg) => {
            eprintln!("error: {msg}");
            process::exit(2);
        }
    };

    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut server = McpServer::new(allowed_roots);
    if let Err(err) = server.serve_stdio(stdin.lock(), stdout.lock()) {
        eprintln!("server io error: {err}");
        process::exit(1);
    }
}
