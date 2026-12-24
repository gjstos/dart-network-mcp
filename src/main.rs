use dnm::{daemon, keystore, proxy, takeover, upgrade};
use std::time::Duration;

const HELP: &str = "dart-network-mcp: MCP server for the HTTP traffic of Dart/Flutter apps\n\n\
USAGE:\n  dart_network_mcp              stdio MCP proxy (starts the shared daemon when needed)\n  \
dart_network_mcp --daemon     run the shared daemon in the foreground\n  \
dart_network_mcp --takeover   stop any legacy (Dart) MCP process\n  \
dart_network_mcp --upgrade    pull the clone and rebuild\n  \
dart_network_mcp --check-update  report whether the installed build is behind the remote\n  \
dart_network_mcp --hand-over-key <new>  give the data key to a new build (install.sh uses it)\n  \
dart_network_mcp --version\n";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let has = |f: &str| args.iter().any(|a| a == f);
    if has("--version") || has("-V") {
        println!("dart_network_mcp {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    if has("--help") || has("-h") {
        print!("{HELP}");
        return;
    }
    daemon::exe_path();
    if has("--adopt-key") {
        // Internal: called by the previous build during an upgrade.
        std::process::exit(match keystore::adopt_from_stdin() {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("dart-network-mcp: {e}");
                1
            }
        });
    }
    if let Some(i) = args.iter().position(|a| a == "--hand-over-key") {
        let done = match args.get(i + 1) {
            Some(new) => keystore::hand_over(new.as_ref()),
            None => Err("--hand-over-key needs the path of the new binary".into()),
        };
        std::process::exit(match done {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("dart-network-mcp: {e}");
                1
            }
        });
    }
    if has("--upgrade") || has("--check-update") {
        std::process::exit(upgrade::run(&args));
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let dir = daemon::resolve_data_dir();
    let code = if has("--takeover") {
        let _ = daemon::ensure_data_dir(&dir);
        rt.block_on(async {
            tokio::task::spawn_blocking(move || takeover::run(&dir))
                .await
                .unwrap_or(1)
        })
    } else if has("--daemon") {
        rt.block_on(daemon::run(dir))
    } else {
        let _ = daemon::ensure_data_dir(&dir);
        rt.block_on(proxy::run(dir, Duration::from_secs(20)))
    };
    // The blocking stdin read would otherwise keep the runtime from shutting down.
    std::process::exit(code);
}
