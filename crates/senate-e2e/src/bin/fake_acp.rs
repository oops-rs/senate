//! The scripted ACP agent of `senate_acp::fake`, as a process on stdio, for
//! the end-to-end suite to run under `senate acp`. `FAKE_ACP_NO_LOAD=1`
//! turns off `loadSession`.

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let options = senate_acp::fake::FakeOptions {
        load_session: std::env::var_os("FAKE_ACP_NO_LOAD").is_none(),
    };
    senate_acp::fake::serve(tokio::io::stdin(), tokio::io::stdout(), options).await
}
