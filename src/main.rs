use std::io;
use std::path::PathBuf;
use std::process;

use orquestador_personal_mcp::db::EventStore;
use orquestador_personal_mcp::mcp::server::McpServer;

struct CliConfig {
    allowed_roots: Vec<PathBuf>,
    db_path: Option<PathBuf>,
    branch: String,
}

fn parse_cli_args(args: &[String]) -> Result<CliConfig, String> {
    let mut allowed_roots = Vec::new();
    let mut db_path = None;
    let mut branch = "main".to_string();
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "--allowed-root" => {
                let Some(val) = args.get(i + 1) else {
                    return Err("missing value after --allowed-root".to_string());
                };
                allowed_roots.push(PathBuf::from(val));
                i += 2;
            }
            "--db" => {
                let Some(val) = args.get(i + 1) else {
                    return Err("missing value after --db".to_string());
                };
                db_path = Some(PathBuf::from(val));
                i += 2;
            }
            "--branch" => {
                let Some(val) = args.get(i + 1) else {
                    return Err("missing value after --branch".to_string());
                };
                branch = val.clone();
                i += 2;
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }

    if allowed_roots.is_empty() {
        return Err("at least one --allowed-root <path> is required".to_string());
    }

    Ok(CliConfig {
        allowed_roots,
        db_path,
        branch,
    })
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cfg = match parse_cli_args(&args) {
        Ok(cfg) => cfg,
        Err(msg) => {
            eprintln!("error: {msg}");
            process::exit(2);
        }
    };

    let store = match &cfg.db_path {
        Some(path) => match EventStore::open(path) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("database error: {e}");
                process::exit(1);
            }
        },
        None => match EventStore::open_in_memory() {
            Ok(s) => s,
            Err(e) => {
                eprintln!("database error: {e}");
                process::exit(1);
            }
        },
    };

    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut server = McpServer::with_store(cfg.allowed_roots, store, cfg.branch);
    if let Err(err) = server.serve_stdio(stdin.lock(), stdout.lock()) {
        eprintln!("server io error: {err}");
        process::exit(1);
    }
}
