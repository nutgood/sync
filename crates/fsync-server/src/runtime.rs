//! Host primitives for a threaded server or an embedded, single-threaded worker.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use std::time::Instant;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use tokio::{
    spawn,
    task::{JoinHandle, spawn_blocking as blocking},
    time,
};
#[cfg(target_arch = "wasm32")]
pub(crate) use web_time::Instant;

// Each browser server lives on its own worker. Its transactions and in-memory
// I/O have no thread pool to hop to, and never hold a lock over an await.
#[cfg(target_arch = "wasm32")]
pub(crate) async fn blocking<T>(f: impl FnOnce() -> T) -> Result<T, tokio::task::JoinError> {
    Ok(f())
}

#[cfg(target_arch = "wasm32")]
pub(crate) struct JoinHandle<T> {
    abort: futures_util::future::AbortHandle,
    value: tokio::sync::oneshot::Receiver<T>,
}

#[cfg(target_arch = "wasm32")]
impl<T> JoinHandle<T> {
    pub(crate) fn abort(&self) {
        self.abort.abort();
    }
}

#[cfg(target_arch = "wasm32")]
impl<T> Future for JoinHandle<T> {
    type Output = Result<T, tokio::sync::oneshot::error::RecvError>;
    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        std::pin::Pin::new(&mut self.value).poll(cx)
    }
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn spawn<T: 'static>(f: impl Future<Output = T> + 'static) -> JoinHandle<T> {
    let (tx, value) = tokio::sync::oneshot::channel();
    let request = crate::http::REQUEST_ID.try_with(|id| *id).ok();
    let (task, abort) = futures_util::future::abortable(async move {
        match request {
            Some(id) => crate::http::REQUEST_ID.scope(id, f).await,
            None => f.await,
        }
    });
    wasm_bindgen_futures::spawn_local(async move {
        if let Ok(value) = task.await {
            let _ = tx.send(value);
        }
    });
    JoinHandle { abort, value }
}

#[cfg(target_arch = "wasm32")]
pub(crate) mod time {
    use std::time::Duration;
    use wasm_bindgen::prelude::*;
    pub(crate) use web_time::Instant;

    #[wasm_bindgen]
    extern "C" {
        #[wasm_bindgen(js_name = setTimeout)]
        fn timer(callback: &js_sys::Function, ms: i32);
    }

    pub(crate) async fn sleep(delay: Duration) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let cb = Closure::once_into_js(move || {
            let _ = tx.send(());
        });
        timer(
            cb.unchecked_ref(),
            delay.as_millis().min(i32::MAX as u128) as i32,
        );
        let _ = rx.await;
    }

    pub(crate) async fn timeout<T>(
        delay: Duration,
        task: impl Future<Output = T>,
    ) -> Result<T, ()> {
        tokio::select! {
            biased;
            value = task => Ok(value),
            () = sleep(delay) => Err(()),
        }
    }

    pub(crate) async fn timeout_at<T>(
        deadline: Instant,
        task: impl Future<Output = T>,
    ) -> Result<T, ()> {
        timeout(deadline.saturating_duration_since(Instant::now()), task).await
    }

    pub(crate) struct Interval {
        next: Instant,
        period: Duration,
    }
    pub(crate) fn interval(period: Duration) -> Interval {
        Interval {
            next: Instant::now(),
            period,
        }
    }
    impl Interval {
        pub(crate) async fn tick(&mut self) {
            if let Some(wait) = self.next.checked_duration_since(Instant::now()) {
                sleep(wait).await;
            }
            self.next = Instant::now() + self.period;
        }
    }
}
