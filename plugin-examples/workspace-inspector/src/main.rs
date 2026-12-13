#[tokio::main]
async fn main() -> psess_plugin::Result<()> {
    psess_workspace_inspector::plugin()?.run().await
}
