//! The operator's invite mint.
//!
//! Invites are minted on a Unix domain socket owned by the service user, mode
//! 0600, under the state root. The HTTP router has no invite path, so the
//! reverse proxy has nothing to forward: reaching the mint takes a local
//! process running as the service user, not a peer-address test.
//!
//! Wire: the client writes one line, the number of hours. The daemon answers
//! one JSON line, `{"invite": "<token>"}` or `{"error": "<why>"}`.

use crate::catalog::Catalog;
use anyhow::{Context, bail, ensure};
use chrono::Utc;
use serde_json::{Value, json};
use std::{
    os::unix::{
        fs::{FileTypeExt, PermissionsExt},
        net::UnixStream as StdUnixStream,
    },
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    sync::Mutex,
};

/// An invite lives between one hour and thirty days.
const MAX_HOURS: u32 = 24 * 30;
const REQUEST_LIMIT: u64 = 32;

pub(crate) fn socket_path(runtime_root: &Path) -> PathBuf {
    runtime_root.join("service").join("invite.sock")
}

/// Binds the mint socket, replacing a stale socket left by a previous run and
/// refusing anything else at the path. The socket is created under a 0177 umask
/// so it is never visible with wider permissions.
pub(crate) fn bind(path: &Path) -> anyhow::Result<UnixListener> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => {
            ensure!(
                metadata.file_type().is_socket(),
                "{} exists and is not a socket",
                path.display()
            );
            std::fs::remove_file(path).context("removing a stale invite socket")?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("inspecting the invite socket path"),
    }
    // SAFETY: umask only swaps the process file-creation mask.
    let previous = unsafe { libc::umask(0o177) };
    let bound = UnixListener::bind(path);
    unsafe { libc::umask(previous) };
    let listener = bound.with_context(|| format!("binding {}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

pub(crate) async fn serve(listener: UnixListener, catalog: Arc<Mutex<Catalog>>) -> anyhow::Result<()> {
    loop {
        let (stream, _) = listener.accept().await.context("accepting on the invite socket")?;
        let catalog = catalog.clone();
        tokio::spawn(async move {
            if let Err(error) = answer(stream, &catalog).await {
                tracing::warn!(%error, "an invite request failed");
            }
        });
    }
}

async fn answer(stream: UnixStream, catalog: &Mutex<Catalog>) -> anyhow::Result<()> {
    let (read, mut write) = stream.into_split();
    let mut line = String::new();
    BufReader::new(read.take(REQUEST_LIMIT)).read_line(&mut line).await?;
    let reply = match mint(catalog, line.trim()).await {
        Ok(token) => json!({"invite": token}),
        Err(message) => json!({"error": message}),
    };
    write.write_all(format!("{reply}\n").as_bytes()).await?;
    Ok(())
}

async fn mint(catalog: &Mutex<Catalog>, hours: &str) -> Result<String, String> {
    let hours: u32 = hours
        .parse()
        .map_err(|_| "the request is a whole number of hours".to_owned())?;
    if hours == 0 || hours > MAX_HOURS {
        return Err("an invite lives between 1 hour and 30 days".into());
    }
    catalog
        .lock()
        .await
        .mint_invite(Utc::now(), chrono::Duration::hours(i64::from(hours)))
        .map_err(|error| {
            tracing::error!(%error, "an invite could not be minted");
            "the invite could not be minted".to_owned()
        })
}

/// The operator command: asks the running daemon at `runtime_root` for an invite.
pub(crate) fn request(runtime_root: &Path, hours: u32) -> anyhow::Result<String> {
    use std::io::{BufRead, Write};
    let path = socket_path(runtime_root);
    let mut stream = StdUnixStream::connect(&path)
        .with_context(|| format!("no daemon is listening at {}", path.display()))?;
    writeln!(stream, "{hours}")?;
    let mut reply = String::new();
    std::io::BufReader::new(stream).read_line(&mut reply)?;
    let reply: Value = serde_json::from_str(&reply).context("the daemon's answer is not JSON")?;
    match (reply["invite"].as_str(), reply["error"].as_str()) {
        (Some(token), _) => Ok(token.to_owned()),
        (None, Some(error)) => bail!("{error}"),
        (None, None) => bail!("the daemon's answer names neither an invite nor an error"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    fn catalog(directory: &Path) -> Arc<Mutex<Catalog>> {
        Arc::new(Mutex::new(Catalog::open(directory.join("catalog.cc")).unwrap()))
    }

    async fn serving(root: &Path) -> Arc<Mutex<Catalog>> {
        std::fs::create_dir_all(root.join("service")).unwrap();
        let catalog = catalog(root);
        let listener = bind(&socket_path(root)).unwrap();
        tokio::spawn(serve(listener, catalog.clone()));
        catalog
    }

    async fn ask(root: &Path, hours: u32) -> anyhow::Result<String> {
        let root = root.to_owned();
        tokio::task::spawn_blocking(move || request(&root, hours)).await.unwrap()
    }

    #[tokio::test]
    async fn the_socket_is_private_and_its_token_enrols_exactly_once() {
        let directory = tempfile::tempdir().unwrap();
        let catalog = serving(directory.path()).await;
        let mode = std::fs::metadata(socket_path(directory.path())).unwrap().mode();
        assert_eq!(mode & 0o777, 0o600, "mode {mode:o}");
        let token = ask(directory.path(), 2).await.unwrap();
        let mut catalog = catalog.lock().await;
        assert!(catalog.sign_in("google:deru", Some(&token), Utc::now()).unwrap().is_ok());
        assert!(catalog.sign_in("google:other", Some(&token), Utc::now()).unwrap().is_err());
    }

    #[tokio::test]
    async fn an_invite_lives_one_hour_to_thirty_days_and_expires_at_its_hours() {
        let directory = tempfile::tempdir().unwrap();
        let catalog = serving(directory.path()).await;
        for hours in [0, 24 * 30 + 1] {
            let error = ask(directory.path(), hours).await.unwrap_err();
            assert!(error.to_string().contains("between 1 hour and 30 days"), "{hours}: {error}");
        }
        let longest = ask(directory.path(), 24 * 30).await.unwrap();
        let shortest = ask(directory.path(), 1).await.unwrap();
        let mut catalog = catalog.lock().await;
        let in_two_hours = Utc::now() + chrono::Duration::hours(2);
        assert!(catalog.sign_in("a", Some(&shortest), in_two_hours).unwrap().is_err());
        let in_thirty_days = Utc::now() + chrono::Duration::days(30) - chrono::Duration::minutes(1);
        assert!(catalog.sign_in("b", Some(&longest), in_thirty_days).unwrap().is_ok());
    }

    #[tokio::test]
    async fn binding_replaces_a_stale_socket_and_refuses_a_regular_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("invite.sock");
        drop(bind(&path).unwrap());
        assert!(path.exists(), "the dropped listener leaves its socket file");
        drop(bind(&path).unwrap());
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, "not a socket").unwrap();
        assert!(bind(&path).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "not a socket");
    }

    #[tokio::test]
    async fn a_request_that_is_not_hours_mints_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let catalog = serving(directory.path()).await;
        let root = directory.path().to_owned();
        let reply = tokio::task::spawn_blocking(move || {
            use std::io::{Read, Write};
            let mut stream = StdUnixStream::connect(socket_path(&root)).unwrap();
            writeln!(stream, "soon").unwrap();
            let mut reply = String::new();
            stream.read_to_string(&mut reply).unwrap();
            reply
        })
        .await
        .unwrap();
        assert!(reply.contains("error"), "{reply}");
        assert!(catalog.lock().await.sign_in("x", Some("anything"), Utc::now()).unwrap().is_err());
    }

    #[tokio::test]
    async fn a_socket_path_that_cannot_be_inspected_is_an_error_not_a_free_path() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("file");
        std::fs::write(&file, "x").unwrap();
        let error = bind(&file.join("invite.sock")).unwrap_err();
        assert!(format!("{error:#}").contains("inspecting the invite socket path"), "{error:#}");
    }
}
