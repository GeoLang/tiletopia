pub(crate) async fn run_past_disconnect<T: Send + 'static>(
    work: impl Future<Output = T> + Send + 'static,
) -> T {
    // hyper drops the handler future when the client disconnects, and spawned tasks run on
    tokio::spawn(work)
        .await
        .expect("a task that outlives its request panicked")
}
