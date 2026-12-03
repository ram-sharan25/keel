const USAGE: &str = "\
usage: keel <command> [options]

commands:
  serve [--socket P] [--state-dir D] [--retention-days N]
  list
  start [--id ID] [--cwd DIR] [--size COLSxROWS] [--no-file] [--history OLD-ID] [--env K=V]... -- CMD [ARGS...]
  write [--raw] ID TEXT
  resize ID COLS ROWS
  kill [--forget] ID
  attach [--replay-only] ID

options:
  --version  print the version
  --help     print this usage
";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--version") => println!("keel {}", env!("CARGO_PKG_VERSION")),
        Some("--help") | Some("-h") => print!("{USAGE}"),
        Some("serve" | "list" | "start" | "write" | "resize" | "kill" | "attach") => {
            eprintln!("keel {}: not implemented yet", args[0]);
            std::process::exit(2);
        }
        _ => {
            eprint!("{USAGE}");
            std::process::exit(2);
        }
    }
}
