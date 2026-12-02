//! steer: you make the decisions, Claude Code does the typing.
//!
//!   steer serve    run the localhost dashboard (started automatically)
//!   steer mcp      MCP server that Claude Code launches
//!   steer hook     hook handler that Claude Code runs
//!   steer open     open the dashboard in a browser
//!   steer status   say whether the dashboard is running
//!   steer stop     stop the dashboard

mod hook;
mod http;
mod mcp;
mod server;
mod store;
mod util;

use std::time::Duration;

const HELP: &str = "steer: you make the decisions, Claude Code does the typing.

Usage: steer <command>

  open      open the dashboard (starts it if needed)
  status    show whether the dashboard is running
  stop      stop the dashboard
  serve     run the dashboard in the foreground
  mcp       MCP server (Claude Code runs this)
  hook      hook handler (Claude Code runs this)
  version   print the version

Environment: STEER_PORT (4777), STEER_HOME (~/.steer), STEER_NO_BROWSER=1,
STEER_IDLE_MINUTES (60, 0 = never exit), STEER_TERMINAL_QUESTIONS=1";

fn main() {
    let cmd = std::env::args().nth(1).unwrap_or_default();
    let code = match cmd.as_str() {
        "serve" => server::run(),
        "mcp" => mcp::run(),
        "hook" => hook::run(),
        "open" => {
            if util::ensure_server() {
                util::open_browser(&util::url());
                println!("{}", util::url());
                0
            } else {
                eprintln!("steer: the dashboard did not start; see {}", util::home().join("server.log").display());
                1
            }
        }
        "status" => {
            if util::server_alive() {
                println!("running at {}", util::url());
                0
            } else {
                println!("not running");
                1
            }
        }
        "stop" => {
            let _ = http::call(util::port(), "POST", "/api/shutdown", None, Duration::from_secs(2));
            0
        }
        "version" | "--version" | "-V" => {
            println!("steer {}", util::VERSION);
            0
        }
        "" | "help" | "--help" | "-h" => {
            println!("{HELP}");
            0
        }
        other => {
            eprintln!("steer: unknown command '{other}'\n\n{HELP}");
            2
        }
    };
    std::process::exit(code);
}
