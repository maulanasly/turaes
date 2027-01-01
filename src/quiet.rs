//! Heavy work that must not slow the dashboard down.

use std::future::Future;

use turaes_core::{Error, Result};

/// Run `work` on a thread of its own with the lowest priority.
///
/// On a one-core server, decrypting and hashing a build on the shared threads
/// makes every request wait for its turn between chunks. The system gives a
/// low-priority thread only the time nobody else wants.
///
/// `work` gets its own runtime: create HTTP clients inside it, and keep the
/// database outside.
pub async fn run<T, F, Fut>(work: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = Result<T>>,
{
    let (done, result) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("turaes-quiet".into())
        .spawn(move || {
            lower_priority();
            let out = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(Error::from)
                .and_then(|rt| rt.block_on(work()));
            let _ = done.send(out);
        })?;
    result
        .await
        .map_err(|_| Error::Internal("background work stopped unexpectedly".into()))?
}

/// On Linux this applies to the calling thread and the threads it starts, not
/// to the whole process. Elsewhere it would, so it is left alone.
fn lower_priority() {
    #[cfg(target_os = "linux")]
    if let Err(e) = rustix::process::setpriority_process(None, 19) {
        tracing::debug!(error = %e, "cannot lower the priority of background work");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn only_the_work_gets_a_low_priority() {
        let nice = || rustix::process::getpriority_process(None).unwrap();
        let before = nice();
        let (own, file_io) = run(move || async move {
            let file_io = tokio::task::spawn_blocking(nice).await.unwrap();
            Ok((nice(), file_io))
        })
        .await
        .unwrap();
        assert_eq!((own, file_io), (19, 19));
        assert_eq!(nice(), before);
    }

    #[tokio::test]
    async fn errors_and_panics_come_back() {
        let failed = run(|| async { Err::<(), _>(Error::BadRequest("no".into())) }).await;
        assert!(matches!(failed, Err(Error::BadRequest(_))));
        let panicked = run(|| async { panic!("boom") as Result<()> }).await;
        assert!(matches!(panicked, Err(Error::Internal(_))));
    }
}
