use axum::serve::ListenerExt;
use org_core::AppState;
use org_server::try_build_app;
use std::path::PathBuf;
use std::process::ExitCode;

const VERSION: &str = env!("CARGO_PKG_VERSION");

fn print_usage() {
    eprintln!(
        "Usage:\n  pod-org-host --version\n  pod-org-host serve --data <DIR> --listen <HOST:PORT> [--org-name <NAME>] [--bootstrap-token <TOKEN>]"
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
            "--bootstrap-token" => {
                i += 1;
                bootstrap_token = args.get(i).cloned();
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

    // Keep platform-injected credentials out of process arguments and logs.
    // The CLI flag remains available for existing deployments.
    let bootstrap_token = bootstrap_token.or_else(|| {
        std::env::var("POD_ORG_BOOTSTRAP_TOKEN")
            .ok()
            .filter(|value| !value.trim().is_empty())
    });
    let (state, plain_bootstrap) =
        match AppState::open(&data_dir, org_name.as_deref(), bootstrap_token.as_deref()) {
            Ok(pair) => pair,
            Err(err) => {
                eprintln!("failed to initialize pod-org-host: {err}");
                return ExitCode::FAILURE;
            }
        };

    if let (None, Some(token)) = (bootstrap_token, plain_bootstrap) {
        println!("BOOTSTRAP_TOKEN={token}");
    }

    let listener = match tokio::net::TcpListener::bind(&listen_addr).await {
        Ok(l) => l,
        Err(err) => {
            eprintln!("failed to bind {listen_addr}: {err}");
            return ExitCode::FAILURE;
        }
    };

    println!(
        "pod-org-host listening on {} (org_id={})",
        listen_addr, state.org_id
    );

    let Ok(app) = try_build_app(state.clone()) else {
        eprintln!("failed to initialize managed Host activity");
        return ExitCode::FAILURE;
    };
    // A small SSE delta can follow the response headers before their ACK.
    // Send it immediately, even when the client keeps the connection open.
    let listener = listener.tap_io(|socket| {
        if let Err(error) = socket.set_nodelay(true) {
            eprintln!("could not set TCP_NODELAY: {error}");
        }
    });
    let server = axum::serve(listener, app).with_graceful_shutdown(async {
        let _ = tokio::signal::ctrl_c().await;
    });

    let result = tokio::select! {
        result = server => result,
        () = org_server::activity::run(state) => return ExitCode::FAILURE,
    };
    if let Err(err) = result {
        eprintln!("server error: {err}");
        return ExitCode::FAILURE;
    }

    ExitCode::SUCCESS
}
