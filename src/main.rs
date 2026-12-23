//! Keeps an MCP server asleep until the client really calls it.

#[cfg(not(target_os = "linux"))]
compile_error!("mcp-nap works only on Linux");

mod lines;
mod proxy;
mod server;

use std::path::PathBuf;
use std::time::Duration;
use std::{env, process};

use proxy::Proxy;

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let minutes = args.first().and_then(|minutes| minutes.parse::<f64>().ok());
    let idle = minutes.and_then(|minutes| Duration::try_from_secs_f64(minutes * 60.0).ok());
    let (Some(idle), true) = (idle, args.len() > 1) else {
        eprintln!("usage: mcp-nap <idle minutes, 0 = never stop> <server command> [args...]");
        process::exit(2);
    };
    let cache_home = match env::var_os("XDG_CACHE_HOME") {
        Some(path) => PathBuf::from(path),
        None => PathBuf::from(env::var_os("HOME").expect("HOME is not set")).join(".cache"),
    };
    let proxy = Proxy::new(args[1..].to_vec(), idle, cache_home.join("mcp-nap"));
    process::exit(proxy.run());
}
