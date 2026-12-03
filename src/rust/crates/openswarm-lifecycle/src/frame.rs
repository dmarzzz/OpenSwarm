//! Bounded framing; peer authentication must happen before these readers run.

use std::{io, time::Duration};

use serde::{de::DeserializeOwned, Serialize};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::protocol::{Reply, Request, Response, MAX_REQUEST, MAX_RESPONSE};

/// The entire prefix/body read or write must finish within this deadline.
pub const FRAME_DEADLINE: Duration = Duration::from_secs(2);

/// Framing errors retain their category without requiring string parsing.
#[derive(Debug, Error)]
pub enum FrameError {
    #[error("lifecycle frame length is invalid")]
    Length,
    #[error("lifecycle frame deadline expired")]
    Deadline,
    #[error("lifecycle frame I/O failed")]
    Io(#[source] io::Error),
    #[error("lifecycle frame schema is invalid")]
    Schema(#[source] serde_json::Error),
    #[error("lifecycle response bounds are invalid")]
    Bounds,
}

/// Read exactly one strict request after the caller authenticated its peer.
pub async fn read_request(reader: &mut (impl AsyncRead + Unpin)) -> Result<Request, FrameError> {
    read(reader, MAX_REQUEST, false).await
}

/// Read a response, checking arithmetic/count bounds before returning facts.
pub async fn read_response(reader: &mut (impl AsyncRead + Unpin)) -> Result<Response, FrameError> {
    let response: Response = read(reader, MAX_RESPONSE, true).await?;
    if let Reply::Facts { page } = &response.reply &&
        !page.valid_bounds()
    {
        return Err(FrameError::Bounds);
    }
    Ok(response)
}

/// Write one request with a bounded encoder and deadline; do not half-close.
pub async fn write_request(
    writer: &mut (impl AsyncWrite + Unpin),
    request: &Request,
) -> Result<(), FrameError> {
    write(writer, request, MAX_REQUEST).await
}

/// Write one response with a bounded encoder and deadline.
pub async fn write_response(
    writer: &mut (impl AsyncWrite + Unpin),
    response: &Response,
) -> Result<(), FrameError> {
    if let Reply::Facts { page } = &response.reply &&
        !page.valid_bounds()
    {
        return Err(FrameError::Bounds);
    }
    write(writer, response, MAX_RESPONSE).await
}

async fn read<T: DeserializeOwned>(
    reader: &mut (impl AsyncRead + Unpin),
    limit: usize,
    response: bool,
) -> Result<T, FrameError> {
    tokio::time::timeout(FRAME_DEADLINE, async {
        let length = reader.read_u32().await.map_err(FrameError::Io)? as usize;
        if length == 0 || length > limit {
            return Err(FrameError::Length);
        }
        let mut buffer = vec![0; length];
        reader.read_exact(&mut buffer).await.map_err(FrameError::Io)?;
        crate::json::validate(&buffer, response).map_err(FrameError::Schema)?;
        serde_json::from_slice(&buffer).map_err(FrameError::Schema)
    })
    .await
    .map_err(|_| FrameError::Deadline)?
}

struct BoundedBuffer {
    bytes: Vec<u8>,
    limit: usize,
    full: bool,
}

impl io::Write for BoundedBuffer {
    fn write(&mut self, input: &[u8]) -> io::Result<usize> {
        if input.len() > self.limit - self.bytes.len() {
            self.full = true;
            return Err(io::Error::other("frame byte limit"));
        }
        self.bytes.extend_from_slice(input);
        Ok(input.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

async fn write<T: Serialize>(
    writer: &mut (impl AsyncWrite + Unpin),
    value: &T,
    limit: usize,
) -> Result<(), FrameError> {
    let mut buffer = BoundedBuffer { bytes: Vec::with_capacity(limit), limit, full: false };
    if let Err(error) = serde_json::to_writer(&mut buffer, value) {
        return Err(if buffer.full { FrameError::Length } else { FrameError::Schema(error) });
    }
    let length = u32::try_from(buffer.bytes.len()).map_err(|_| FrameError::Length)?;
    tokio::time::timeout(FRAME_DEADLINE, async {
        writer.write_u32(length).await?;
        writer.write_all(&buffer.bytes).await?;
        writer.flush().await
    })
    .await
    .map_err(|_| FrameError::Deadline)?
    .map_err(FrameError::Io)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{Command, RecipeDigest};

    #[tokio::test]
    async fn rejects_oversized_length_before_reading_body() {
        let mut bytes = (u32::MAX).to_be_bytes().as_slice().to_owned();
        assert!(matches!(read_request(&mut bytes.as_slice()).await, Err(FrameError::Length)));
        bytes = 0_u32.to_be_bytes().to_vec();
        assert!(matches!(read_request(&mut bytes.as_slice()).await, Err(FrameError::Length)));
    }

    #[tokio::test]
    async fn truncated_or_trailing_json_never_becomes_a_request() {
        let raw = br#"{"protocol":"openswarm.lifecycle.v1"}{}"#;
        let mut bytes = (raw.len() as u32).to_be_bytes().to_vec();
        bytes.extend_from_slice(raw);
        assert!(matches!(read_request(&mut bytes.as_slice()).await, Err(FrameError::Schema(_))));
        bytes.pop();
        assert!(matches!(read_request(&mut bytes.as_slice()).await, Err(FrameError::Io(_))));
    }

    #[tokio::test]
    async fn round_trip_does_not_need_stream_eof() {
        let request =
            Request::new(Command::Describe { recipe: RecipeDigest::from_bytes([42; 32]) });
        let (mut client, mut server) = tokio::io::duplex(1024);
        write_request(&mut client, &request).await.unwrap();
        assert_eq!(read_request(&mut server).await.unwrap(), request);
    }

    #[tokio::test]
    async fn encoder_does_not_allocate_beyond_the_frame_limit() {
        let mut output = Vec::new();
        let oversized = "x".repeat(MAX_REQUEST * 2);
        assert!(matches!(
            write(&mut output, &oversized, MAX_REQUEST).await,
            Err(FrameError::Length)
        ));
        assert!(output.is_empty(), "an invalid message must not write even its length prefix");
    }
}
