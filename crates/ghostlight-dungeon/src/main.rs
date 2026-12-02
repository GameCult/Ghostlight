mod api;
mod app_session;
mod auth_guard;
mod begin;
mod catalog;
mod heimdall;
mod idunn_health;
mod invite;
mod play;
mod runtime;
mod session_refresh;
mod state_layout;
mod timelines;

use anyhow::bail;
use std::path::PathBuf;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = std::env::args_os().skip(1).collect::<Vec<_>>();
    let state_root = match args.as_slice() {
        [command, flag, path, hours] if command == "invite" && flag == "--state-root" => {
            let hours = hours.to_string_lossy().parse::<u32>()?;
            println!("{}", invite::request(&PathBuf::from(path), hours)?);
            return Ok(());
        }
        [flag, path] if flag == "--state-root" => Some(PathBuf::from(path)),
        [] => None,
        _ => bail!("usage: ghostlight-dungeon [--state-root PATH] | ghostlight-dungeon invite --state-root PATH HOURS"),
    };
    runtime::run(state_root).await
}
