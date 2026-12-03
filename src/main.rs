use keel::client::{self, Client};
use keel::protocol::{self, ListReply, Request, StartRequest};
use keel::{paths, server};
use std::collections::BTreeMap;
use std::io::{BufRead, Write};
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

every command except serve takes --socket P (or KEEL_SOCKET).  write, kill
and attach take their flags anywhere before a --; after it nothing is a flag.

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

/// Takes `--socket P` out of `args` wherever it stands before a `--`.
fn take_socket(args: &mut Vec<String>) -> Result<Option<PathBuf>, String> {
    let end = args.iter().position(|a| a == "--").unwrap_or(args.len());
    match args[..end].iter().position(|a| a == "--socket") {
        None => Ok(None),
        Some(i) if i + 1 < end => {
            let value = args.remove(i + 1);
            args.remove(i);
            Ok(Some(PathBuf::from(value)))
        }
        Some(_) => Err("--socket needs a value".into()),
    }
}

fn connect(socket: Option<PathBuf>) -> Result<Client, String> {
    let home = std::env::var_os("HOME").ok_or("HOME is not set")?;
    let paths = paths::resolve(socket, None, &|k| std::env::var(k).ok(), Path::new(&home));
    Ok(client::new(paths.socket))
}

/// Calls the owner, naming the socket when it cannot be reached.
fn call(client: &Client, request: &Request) -> Result<serde_json::Value, String> {
    client.call(request).map_err(|e| describe(client, e))
}

fn describe(client: &Client, e: std::io::Error) -> String {
    match e.kind() {
        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused => {
            format!("cannot reach the owner at {}: {e}", client.socket.display())
        }
        _ => e.to_string(),
    }
}

fn usage_error(msg: &str) -> String {
    format!("{msg}\n{USAGE}")
}

fn list(client: &Client) -> Result<(), String> {
    let reply = call(client, &Request::List)?;
    let reply: ListReply = serde_json::from_value(reply).map_err(|e| e.to_string())?;
    println!("instance {}", reply.instance);
    for t in reply.terminals {
        let state = match (t.alive, t.exit) {
            (true, _) => "alive".to_string(),
            (false, Some(code)) => format!("ended({code})"),
            (false, None) => "ended(?)".to_string(),
        };
        println!(
            "{} {state} {}x{} viewers={} pid={} {} -- {}",
            t.id,
            t.cols,
            t.rows,
            t.viewers,
            t.pid,
            t.cwd,
            t.cmd.join(" ")
        );
    }
    Ok(())
}

fn start(client: &Client, args: &[String]) -> Result<(), String> {
    let split = args.iter().position(|a| a == "--").ok_or_else(|| usage_error("start needs -- CMD"))?;
    let (opts, cmd) = (&args[..split], args[split + 1..].to_vec());
    if cmd.is_empty() {
        return Err(usage_error("start needs a command after --"));
    }
    let (mut id, mut cwd, mut history, mut file) = (None, None, None, true);
    let (mut cols, mut rows) = (80, 24);
    let mut env = BTreeMap::new();
    let mut it = opts.iter();
    while let Some(arg) = it.next() {
        let mut value = || it.next().cloned().ok_or(format!("{arg} needs a value"));
        match arg.as_str() {
            "--id" => id = Some(value()?),
            "--cwd" => cwd = Some(value()?),
            "--history" => history = Some(value()?),
            "--no-file" => file = false,
            "--size" => {
                let v = value()?;
                let parsed = v.split_once('x').and_then(|(c, r)| Some((c.parse().ok()?, r.parse().ok()?)));
                (cols, rows) = parsed.ok_or("--size takes COLSxROWS")?;
            }
            "--env" => {
                let v = value()?;
                let (k, val) = v.split_once('=').ok_or("--env takes K=V")?;
                env.insert(k.to_string(), val.to_string());
            }
            _ => return Err(usage_error(&format!("unknown option {arg}"))),
        }
    }
    if env.is_empty() {
        for name in ["PATH", "HOME", "TERM", "USER"] {
            if let Ok(v) = std::env::var(name) {
                env.insert(name.to_string(), v);
            }
        }
    }
    // The owner wants an absolute directory; a relative one is ours.
    let here = std::env::current_dir().map_err(|e| e.to_string())?;
    let cwd = here.join(cwd.unwrap_or_default()).to_string_lossy().into_owned();
    let reply = call(
        client,
        &Request::Start(StartRequest { id, cmd, cwd, env, cols, rows, file, history }),
    )?;
    println!("{}", reply["id"].as_str().unwrap_or_default());
    Ok(())
}

/// Whether `flag` is among the options, and the arguments left.  A flag
/// counts anywhere before a `--`; everything after `--` is an argument.
fn take_flag<'a>(args: &'a [String], flag: &str) -> (bool, Vec<&'a String>) {
    let end = args.iter().position(|a| a == "--").unwrap_or(args.len());
    let present = args[..end].iter().any(|a| a == flag);
    let after = args.get(end + 1..).unwrap_or_default();
    let rest = args[..end].iter().filter(|a| *a != flag).chain(after).collect();
    (present, rest)
}

fn write(client: &Client, args: &[String]) -> Result<(), String> {
    let (raw, rest) = take_flag(args, "--raw");
    let [id, text] = rest[..] else { return Err(usage_error("write takes ID TEXT")) };
    let mut bytes = text.clone().into_bytes();
    if !raw {
        bytes.push(b'\n');
    }
    call(client, &Request::Write { id: id.clone(), b64: protocol::b64encode(&bytes) })?;
    Ok(())
}

fn resize(client: &Client, args: &[String]) -> Result<(), String> {
    let [id, cols, rows] = args else { return Err(usage_error("resize takes ID COLS ROWS")) };
    let (cols, rows) = (
        cols.parse().map_err(|_| "COLS is not a number")?,
        rows.parse().map_err(|_| "ROWS is not a number")?,
    );
    call(client, &Request::Resize { id: id.clone(), cols, rows })?;
    Ok(())
}

fn kill(client: &Client, args: &[String]) -> Result<(), String> {
    let (forget, rest) = take_flag(args, "--forget");
    let [id] = rest[..] else { return Err(usage_error("kill takes ID")) };
    call(client, &Request::Kill { id: id.clone(), forget })?;
    Ok(())
}

/// Prints output as it comes, forwards stdin lines as input, and returns the
/// program's exit status when `x` arrives.
fn attach(client: &Client, args: &[String]) -> Result<i32, String> {
    let (replay_only, rest) = take_flag(args, "--replay-only");
    let [id] = rest[..] else { return Err(usage_error("attach takes ID")) };
    let mut attached = client.attach(id).map_err(|e| describe(client, e))?;
    if !replay_only {
        let mut writer = attached.writer().map_err(|e| e.to_string())?;
        std::thread::spawn(move || {
            let mut stdin = std::io::stdin().lock();
            let mut line = Vec::new();
            loop {
                line.clear();
                match stdin.read_until(b'\n', &mut line) {
                    Ok(0) | Err(_) => std::process::exit(0),
                    Ok(_) => {
                        if writer.write_all(&protocol::encode(protocol::INPUT, &line)).is_err() {
                            std::process::exit(0);
                        }
                    }
                }
            }
        });
    }
    let mut out = std::io::stdout();
    loop {
        let frame = attached.next_frame().map_err(|e| e.to_string())?;
        let Some(frame) = frame else { return Err("the owner closed the connection".into()) };
        match frame.kind {
            protocol::OUTPUT => {
                if out.write_all(&frame.payload).and_then(|_| out.flush()).is_err() {
                    return Ok(0);
                }
            }
            protocol::REPLAYED if replay_only => return Ok(0),
            protocol::EXIT => {
                let code = std::str::from_utf8(&frame.payload).ok().and_then(|s| s.parse().ok());
                return Ok(code.unwrap_or(1));
            }
            _ => {}
        }
    }
}

fn client_command(name: &str, mut args: Vec<String>) -> Result<i32, String> {
    let socket = take_socket(&mut args)?;
    let client = connect(socket)?;
    match name {
        "list" => list(&client)?,
        "start" => start(&client, &args)?,
        "write" => write(&client, &args)?,
        "resize" => resize(&client, &args)?,
        "kill" => kill(&client, &args)?,
        "attach" => return attach(&client, &args),
        _ => unreachable!(),
    }
    Ok(0)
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
        Some(name @ ("list" | "start" | "write" | "resize" | "kill" | "attach")) => {
            match client_command(name, args[1..].to_vec()) {
                Ok(code) => std::process::exit(code),
                Err(e) => {
                    eprintln!("keel: {e}");
                    std::process::exit(if e.contains("usage: keel") { 2 } else { 1 });
                }
            }
        }
        _ => {
            eprint!("{USAGE}");
            std::process::exit(2);
        }
    }
}
