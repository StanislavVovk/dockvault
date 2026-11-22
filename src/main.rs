mod app;
mod docker;
mod logging;

use crate::app::{App, run};
use crate::docker::{check_health, get_containers};
use crate::logging::init_logging;
use anyhow::Context;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    init_logging();
    let client =
        bollard::Docker::connect_with_local_defaults().context("Cannot create docker client")?;

    check_health(&client).await?;

    let infos = get_containers(&client).await?;

    let mut app = App::new(infos);

    let mut terminal = ratatui::init();
    let result = run(&mut terminal, &mut app);

    ratatui::restore();
    result
}
