use std::{
    io,
    path::Path,
    pin::Pin,
    task::{Context, Poll, ready},
};

use bytes::Bytes;
use http_body::{Body, Frame, SizeHint};
use tokio::{
    fs::File,
    io::{AsyncRead, ReadBuf},
};

struct Upload {
    file: File,
    remaining: u64,
}

impl Body for Upload {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        if self.remaining == 0 {
            return Poll::Ready(None);
        }
        let mut chunk = [0; 16384];
        let limit = usize::try_from(self.remaining)
            .unwrap_or(usize::MAX)
            .min(chunk.len());
        let Some(slice) = chunk.get_mut(..limit) else {
            return Poll::Ready(Some(Err(io::Error::other("invalid upload chunk"))));
        };
        let mut buffer = ReadBuf::new(slice);
        ready!(Pin::new(&mut self.file).poll_read(cx, &mut buffer))?;
        let bytes = buffer.filled();
        if bytes.is_empty() {
            return Poll::Ready(Some(Err(io::ErrorKind::UnexpectedEof.into())));
        }
        self.remaining -= u64::try_from(bytes.len()).map_err(io::Error::other)?;
        Poll::Ready(Some(Ok(Frame::data(Bytes::copy_from_slice(bytes)))))
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.remaining)
    }
}

pub(super) async fn part(path: &Path) -> io::Result<reqwest::multipart::Part> {
    let file = File::open(path).await?;
    let meta = file.metadata().await?;
    if !meta.is_file() || meta.len() > 2 * 1024 * 1024 * 1024 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid calendar file",
        ));
    }
    let length = meta.len();
    Ok(reqwest::multipart::Part::stream_with_length(
        reqwest::Body::wrap(Upload {
            file,
            remaining: length,
        }),
        length,
    )
    .file_name("calendar.ics"))
}
