//! The Senate app's requests from a paired device (remote protocol v5).
//!
//! `crate::remote::app` admits a request first: it is one the app makes,
//! carries no session selector, and the device holds the scope it needs
//! (and verified its user, for a Speaker-level act). What is admitted runs
//! here as the person's own, like the signed app's on this machine, under
//! the origin `remote-app` so the log says where it came from.

use super::*;
use crate::remote::AppStream;
use tokio::io::{AsyncBufRead, AsyncWrite};

/// The origin the log records for a paired device's act.
pub(crate) const REMOTE_APP: &str = "remote-app";

impl Front {
    /// One admitted request. The local confirmation an app request needs
    /// on this Mac is the device's own user verification instead, checked
    /// before this is called.
    pub(crate) async fn remote_app_call(self: &Arc<Self>, request: Request) -> Reply {
        approval_guard::VERIFIED_ORIGIN
            .scope(REMOTE_APP, async {
                match request {
                    // The person's own listing, transcript titles included.
                    Request::Sessions => wrap(self.primary().on_sessions(true).await),
                    request => Box::pin(self.dispatch_authorized(request)).await,
                }
            })
            .await
    }

    /// Serve one of the app's streams on a paired device's connection,
    /// line for line what the local socket serves. Ends when the device
    /// closes the connection or sends anything.
    pub(crate) async fn remote_app_stream(
        self: &Arc<Self>,
        stream: AppStream,
        reader: impl AsyncBufRead + Unpin + Send,
        write: impl AsyncWrite + Unpin + Send,
    ) {
        // The remote listener ends its connections itself on shutdown.
        let (_running, shutdown) = watch::channel(false);
        match stream {
            AppStream::Watch => Box::pin(serve_watch(self, reader, write, shutdown)).await,
            AppStream::Timeline { session_id, after } => {
                Box::pin(session_timeline::serve(
                    self.primary(),
                    session_id,
                    after,
                    reader,
                    write,
                    shutdown,
                ))
                .await;
            }
            AppStream::Activity { committees, after } => {
                Box::pin(activity::serve(
                    self.primary(),
                    committees,
                    after,
                    reader,
                    write,
                    shutdown,
                ))
                .await;
            }
        }
    }
}
