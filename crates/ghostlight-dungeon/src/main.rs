mod api;
mod app_session;
mod auth_guard;
mod begin;
mod catalog;
mod heimdall;
mod idunn_health;
mod invite;
mod knobs;
mod page;
#[cfg(test)]
mod playtest;
mod play;
mod run_ahead;
mod runtime;
mod session_refresh;
mod state_layout;
#[cfg(test)]
mod test_support;
mod timelines;
mod turn_log;
mod vaults;
mod verbs;
mod waves;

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
        [command, flag, path, profile] if command == "import-vault" && flag == "--state-root" => {
            println!("{}", vaults::import(&PathBuf::from(path), &profile.to_string_lossy())?);
            return Ok(());
        }
        [flag, path] if flag == "--state-root" => Some(PathBuf::from(path)),
        [] => None,
        _ => bail!("usage: ghostlight-dungeon [--state-root PATH] | ghostlight-dungeon invite --state-root PATH HOURS | ghostlight-dungeon import-vault --state-root PATH PROFILE"),
    };
    runtime::run(state_root).await
}
