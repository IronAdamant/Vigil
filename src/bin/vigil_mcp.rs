fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(first) = args.first().map(String::as_str) {
        match first {
            "--version" | "-V" | "version" if args.len() == 1 => {
                println!("vigil-mcp {}", env!("CARGO_PKG_VERSION"));
                return;
            }
            "--help" | "-h" | "help" if args.len() == 1 => {
                println!(
                    "vigil-mcp {}\nJSON-RPC 2.0 MCP server over stdio for Vigil.\n\nUsage:\n  vigil-mcp              Start stdio MCP server\n  vigil-mcp --version    Print version\n  vigil-mcp --help       Print this help",
                    env!("CARGO_PKG_VERSION")
                );
                return;
            }
            other => {
                eprintln!(
                    "vigil-mcp: unknown argument {other:?} (expected no arguments, --help, or --version)"
                );
                std::process::exit(2);
            }
        }
    }
    std::process::exit(vigil::mcp::serve(&vigil::mcp::server()));
}
