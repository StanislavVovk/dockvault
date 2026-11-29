mod app;
mod backup;
mod docker;
mod headless;
mod logging;
mod names;
mod theme;
mod ui;

use crate::app::{App, run};
use crate::docker::{check_health, get_containers};
use crate::logging::init_logging;
use anyhow::Context;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    init_logging();
    let client =
        bollard::Docker::connect_with_local_defaults().context("Cannot create docker client")?;

    let status = check_health(&client).await?;

    backup::remove_leftover_helpers(&client).await;

    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("backup") => return headless::run(client, &args[1..]).await,
        Some(other) => anyhow::bail!("unknown command `{other}`\n{}", headless::USAGE),
        None => {}
    }

    let infos = get_containers(&client).await?;

    let mut app = App::new(client, infos, status);

    let mut terminal = ratatui::init();
    let result = run(&mut terminal, &mut app);

    ratatui::restore();
    result
}
