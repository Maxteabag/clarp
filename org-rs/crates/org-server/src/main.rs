use org_core::AppState;
use org_server::build_app;
use std::path::PathBuf;
use std::process::ExitCode;

const VERSION: &str = env!("CARGO_PKG_VERSION");

fn print_usage() {
    eprintln!(
        "Usage:\n  pod-org-host --version\n  pod-org-host serve --data <DIR> --listen <HOST:PORT> [--org-name <NAME>] [--bootstrap-token <TOKEN> | --bootstrap-token-file <FILE>]"
    );
}

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        print_usage();
        return ExitCode::from(2);
    }

    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("pod-org-host {VERSION}");
        return ExitCode::SUCCESS;
    }

    if args[0] != "serve" {
        eprintln!("unknown subcommand: {}", args[0]);
        print_usage();
        return ExitCode::from(2);
    }

    let mut data_dir: Option<PathBuf> = None;
    let mut listen_addr: Option<String> = None;
    let mut org_name: Option<String> = None;
    let mut bootstrap_token: Option<String> = None;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--data" => {
                i += 1;
                data_dir = args.get(i).map(PathBuf::from);
            }
            "--listen" => {
                i += 1;
                listen_addr = args.get(i).cloned();
            }
            "--org-name" => {
                i += 1;
                org_name = args.get(i).cloned();
            }
            "--bootstrap-token" | "--bootstrap-token-file" => {
                let from_file = args[i] == "--bootstrap-token-file";
                i += 1;
                let Some(value) = args.get(i).filter(|v| !v.starts_with("--")) else {
                    eprintln!("missing bootstrap token or file");
                    return ExitCode::from(2);
                };
                if bootstrap_token.is_some() {
                    eprintln!("provide only one source for the bootstrap token");
                    return ExitCode::from(2);
                }
                let token = if from_file {
                    match std::fs::read_to_string(value) {
                        Ok(text) => text.trim_end_matches(['\r', '\n']).to_owned(),
                        Err(err) => {
                            eprintln!("cannot read bootstrap token file: {err}");
                            return ExitCode::FAILURE;
                        }
                    }
                } else {
                    value.clone()
                };
                if token.trim().is_empty() || token.contains(['\r', '\n']) {
                    eprintln!("expected a single non-empty bootstrap token");
                    return ExitCode::from(2);
                }
                bootstrap_token = Some(token);
            }
            "--help" | "-h" => {
                print_usage();
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("unknown flag: {other}");
                print_usage();
                return ExitCode::from(2);
            }
        }
        i += 1;
    }

    let Some(data_dir) = data_dir else {
        eprintln!("missing required flag: --data <DIR>");
        return ExitCode::from(2);
    };
    let listen_addr = listen_addr.unwrap_or_else(|| "127.0.0.1:8080".to_string());

    let (state, plain_bootstrap) =
        match AppState::open(&data_dir, org_name.as_deref(), bootstrap_token.as_deref()) {
            Ok(pair) => pair,
            Err(err) => {
                eprintln!("failed to initialize pod-org-host: {err}");
                return ExitCode::FAILURE;
            }
        };

    // Interactive first boot has no other channel for a generated token.
    // A supplied secret is already known to its owner and must stay out of logs.
    if let Some(token) = plain_bootstrap.filter(|_| bootstrap_token.is_none()) {
        println!("BOOTSTRAP_TOKEN={token}");
    }

    let listener = match tokio::net::TcpListener::bind(&listen_addr).await {
        Ok(l) => l,
        Err(err) => {
            eprintln!("failed to bind {listen_addr}: {err}");
            return ExitCode::FAILURE;
        }
    };

    let bound_address = listener
        .local_addr()
        .map(|address| address.to_string())
        .unwrap_or(listen_addr);
    println!(
        "pod-org-host listening on {} (org_id={})",
        bound_address, state.org_id
    );

    let app = build_app(state);
    let server = axum::serve(listener, app).with_graceful_shutdown(async {
        let _ = tokio::signal::ctrl_c().await;
    });

    if let Err(err) = server.await {
        eprintln!("server error: {err}");
        return ExitCode::FAILURE;
    }

    ExitCode::SUCCESS
}
