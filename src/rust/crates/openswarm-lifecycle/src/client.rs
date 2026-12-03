//! Unprivileged client: root-authenticated sockets and request-bound replies.

use crate::{frame, fs::Directory, protocol::*};
use anyhow::{bail, Result};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::net::UnixStream;

/// A client can select only fixed socket names under a trusted root directory.
#[derive(Clone)]
pub struct Client {
    directory: PathBuf,
}

impl Client {
    /// Resolve neither recipes nor privileged paths from untrusted run input.
    pub fn new(directory: impl Into<PathBuf>) -> Result<Self> {
        let directory = directory.into();
        let _trusted = Directory::search(&directory)?;
        Ok(Self { directory })
    }

    async fn exchange(&self, command: Command, emergency: bool) -> Result<Reply> {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        let _trusted = Directory::search(&self.directory)?;
        let path = self.directory.join(if emergency { "stop.sock" } else { "control.sock" });
        let meta = std::fs::symlink_metadata(&path)?;
        if !meta.file_type().is_socket() ||
            meta.uid() != 0 ||
            meta.nlink() != 1 ||
            meta.mode() & 0o007 != 0
        {
            bail!("helper socket ownership/type refused");
        }
        let mut socket =
            tokio::time::timeout(Duration::from_secs(2), UnixStream::connect(&path)).await??;
        if !socket.peer_cred().is_ok_and(|peer| peer.uid() == 0) {
            bail!("helper kernel peer is not root");
        }
        let request = Request { protocol: Version::V1, command };
        frame::write_request(&mut socket, &request).await?;
        // START can stage large images. This socket remains open; losing it cancels original START.
        tokio::time::timeout(Duration::from_secs(120), socket.readable()).await??;
        let response = frame::read_response(&mut socket).await?;
        if let Reply::Refused { code } = response.reply {
            bail!("lifecycle refused: {code:?}");
        }
        Ok(response.reply)
    }

    pub async fn describe(&self, recipe: &RecipeDigest) -> Result<PublicRecipe> {
        match self.exchange(Command::Describe { recipe: recipe.clone() }, false).await? {
            Reply::Described { recipe: registered } if registered.recipe == *recipe => {
                Ok(registered)
            }
            _ => bail!("DESCRIBE reply correlation mismatch"),
        }
    }

    /// A caller must retain its request ID before sending START; errors require STATUS/STOP.
    pub async fn start(&self, recipe: &RecipeDigest, request_id: &RequestId) -> Result<Status> {
        match self
            .exchange(
                Command::Start {
                    recipe: recipe.clone(),
                    request_id: request_id.clone(),
                    warm: false,
                },
                false,
            )
            .await?
        {
            Reply::Started { status }
                if status.request_id == *request_id && status.recipe == *recipe =>
            {
                Ok(status)
            }
            _ => bail!("START reply correlation mismatch"),
        }
    }

    pub async fn status(&self, target: Selector) -> Result<Status> {
        match self.exchange(Command::Status { target: target.clone() }, false).await? {
            Reply::Status { status } if matches_target(&status, &target) => Ok(status),
            _ => bail!("STATUS reply correlation mismatch"),
        }
    }

    pub async fn stop(&self, target: Selector) -> Result<Status> {
        match self.exchange(Command::Stop { target: target.clone() }, true).await? {
            Reply::Stopped { status }
                if matches_target(&status, &target) &&
                    status.state == State::Stopped &&
                    status.readback.as_ref().is_some_and(HostReadback::complete) =>
            {
                Ok(status)
            }
            _ => bail!("STOP reply lacks correlated complete host readback"),
        }
    }

    pub async fn facts(&self, handle: &Handle, role: Role, cursor: u64) -> Result<FactsPage> {
        match self.exchange(Command::Facts { handle: handle.clone(), cursor }, false).await? {
            Reply::Facts { page }
                if page.handle == *handle &&
                    page.role == role &&
                    page.cursor == cursor &&
                    page.valid_bounds() =>
            {
                Ok(page)
            }
            _ => bail!("FACTS reply correlation/bounds mismatch"),
        }
    }

    pub fn socket_directory(&self) -> &Path {
        &self.directory
    }
}

fn matches_target(status: &Status, target: &Selector) -> bool {
    match target {
        Selector::Handle { handle } => status.handle == *handle,
        Selector::Request { request_id } => status.request_id == *request_id,
    }
}
