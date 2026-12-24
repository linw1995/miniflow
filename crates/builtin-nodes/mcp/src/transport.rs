use crate::{McpExecutionError, RuntimeInitializationSnafu};
use snafu::ResultExt;
use std::{
    future::{Future, poll_fn},
    pin::pin,
    sync::{Arc, LazyLock},
};
use tokio::runtime::{Handle, Runtime};

static RUNTIME: LazyLock<Result<Runtime, Arc<std::io::Error>>> = LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .thread_name("mfn-mcp")
        .enable_all()
        .build()
        .map_err(Arc::new)
});

pub(crate) fn runtime_handle() -> Result<Handle, McpExecutionError> {
    match Handle::try_current() {
        Ok(handle) => Ok(handle),
        Err(_) => RUNTIME
            .as_ref()
            .map(|runtime| runtime.handle().clone())
            .map_err(Arc::clone)
            .context(RuntimeInitializationSnafu),
    }
}

pub(crate) fn bind<F: Future>(
    future: F,
) -> Result<impl Future<Output = F::Output>, McpExecutionError> {
    let handle = runtime_handle()?;
    Ok(async move {
        let mut future = pin!(future);
        poll_fn(|context| {
            let _guard = handle.enter();
            future.as_mut().poll(context)
        })
        .await
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_handle_reuses_current_tokio_reactor() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let handle = runtime_handle().unwrap();
            let value = bind(async { 42 }).unwrap().await;
            assert_eq!(value, 42);
            drop(handle);
        });
    }
}
