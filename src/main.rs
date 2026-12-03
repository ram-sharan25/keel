use keel::{paths, server};
use std::path::{Path, PathBuf};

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

fn serve(args: &[String]) -> Result<(), String> {
    let (mut socket, mut state_dir, mut retention_days) = (None, None, 14);
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let mut value = || it.next().cloned().ok_or(format!("{arg} needs a value"));
        match arg.as_str() {
            "--socket" => socket = Some(PathBuf::from(value()?)),
            "--state-dir" => state_dir = Some(PathBuf::from(value()?)),
            "--retention-days" => {
                retention_days = value()?.parse().map_err(|_| "--retention-days takes a number")?
            }
            _ => return Err(format!("unknown option {arg}")),
        }
    }
    let home = std::env::var_os("HOME").ok_or("HOME is not set")?;
    let paths = paths::resolve(socket, state_dir, &|k| std::env::var(k).ok(), Path::new(&home));
    server::serve(server::Options { paths, retention_days }).map_err(|e| e.to_string())
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--version") => println!("keel {}", env!("CARGO_PKG_VERSION")),
        Some("--help") | Some("-h") => print!("{USAGE}"),
        Some("serve") => {
            if let Err(e) = serve(&args[1..]) {
                eprintln!("keel: {e}");
                std::process::exit(1);
            }
        }
        Some("list" | "start" | "write" | "resize" | "kill" | "attach") => {
            eprintln!("keel {}: not implemented yet", args[0]);
            std::process::exit(2);
        }
        _ => {
            eprint!("{USAGE}");
            std::process::exit(2);
        }
    }
}
