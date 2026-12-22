mod app;
mod backup;
mod config;
mod docker;
mod headless;
mod logging;
mod names;
mod notify;
mod progress;
mod target;
mod theme;
mod ui;

use crate::app::{App, run};
use crate::docker::{check_health, get_containers};
use crate::logging::init_logging;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    init_logging();
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let host = target::take_host_flag(&mut args)?;
    if args.first().map(String::as_str) == Some("verify") {
        return headless::verify(&args[1..]).await;
    }

    if args.first().map(String::as_str) == Some("--version") {
        return headless::print_version();
    }

    if args.first().map(String::as_str) == Some("download") {
        return headless::download(&args[1..]).await;
    }

    let client = target::connect(host.as_deref()).await?;

    let status = check_health(&client).await?;

    backup::remove_leftover_helpers(&client).await;

    match args.first().map(String::as_str) {
        Some("backup") => return headless::run(client, &args[1..]).await,
        Some("restore") => return headless::restore(client, &args[1..]).await,
        Some("test-restore") => return headless::test_restore(client, &args[1..]).await,
        Some(other) => anyhow::bail!(
            "unknown command `{other}`\n{}\n{}\n{}\n{}\n{}",
            headless::USAGE,
            headless::VERIFY_USAGE,
            headless::DOWNLOAD_USAGE,
            headless::RESTORE_USAGE,
            headless::TEST_RESTORE_USAGE
        ),
        None => {}
    }

    let infos = get_containers(&client).await?;

    let mut app = App::new(client, infos, status);

    let mut terminal = ratatui::init();
    let result = run(&mut terminal, &mut app);

    ratatui::restore();
    result
}
