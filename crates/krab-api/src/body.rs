use bytes::Bytes;
use http_body::{Body as HttpBody, Frame};
use std::convert::Infallible;
use std::pin::Pin;
use std::task::{Context, Poll, ready};
use tokio::sync::mpsc;

pub enum Body {
    Full(Option<Bytes>),
    Chan(mpsc::Receiver<Bytes>),
    Limited {
        receiver: mpsc::Receiver<Bytes>,
        remaining: u64,
    },
}

impl Body {
    pub fn full(b: impl Into<Bytes>) -> Self {
        Body::Full(Some(b.into()))
    }
}

impl HttpBody for Body {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        match &mut *self {
            Body::Full(b) => Poll::Ready(
                b.take()
                    .filter(|b| !b.is_empty())
                    .map(|b| Ok(Frame::data(b))),
            ),
            Body::Chan(rx) => rx.poll_recv(cx).map(|o| o.map(|b| Ok(Frame::data(b)))),
            Body::Limited {
                receiver,
                remaining,
            } => {
                let Some(mut chunk) = ready!(receiver.poll_recv(cx)) else {
                    return Poll::Ready(None);
                };
                let len = (*remaining).min(chunk.len() as u64);
                *remaining -= len;
                chunk.truncate(len as usize);
                if *remaining == 0 {
                    *self = Self::Full(None);
                }
                Poll::Ready(Some(Ok(Frame::data(chunk))))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt;

    #[tokio::test]
    async fn byte_limit_truncates_across_frames_and_stops_following() {
        let (sender, receiver) = mpsc::channel(2);
        sender.try_send(Bytes::from_static(b"first\n")).unwrap();
        sender
            .try_send(Bytes::from_static("é\n".as_bytes()))
            .unwrap();
        let mut body = Body::Limited {
            receiver,
            remaining: 7,
        };
        assert_eq!(
            body.frame().await.unwrap().unwrap().into_data().unwrap(),
            &b"first\n"[..]
        );
        assert_eq!(
            body.frame().await.unwrap().unwrap().into_data().unwrap(),
            &b"\xc3"[..]
        );
        assert!(sender.is_closed());
        assert!(body.frame().await.is_none());
    }
}
