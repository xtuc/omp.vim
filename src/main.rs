mod approvals;
mod app;
mod backends;
mod dialog;
mod history;
mod nvim;
mod render;
mod status;
mod tables;
mod view;

use anyhow::Result;
use tokio::sync::mpsc;

#[tokio::main]
async fn main() -> Result<()> {
    // Neovim replies share stdin with notifications: a full queue would
    // deadlock outstanding API requests, so the bridge stays unbounded.
    let (events, mut receiver) = mpsc::unbounded_channel();
    let nvim = nvim::Nvim::connect(events);
    let mut app = app::App::new(nvim).await?;
    app.run(&mut receiver).await
}
