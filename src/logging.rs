use tracing_subscriber::EnvFilter;

pub fn init_logging() {
    let file = tracing_appender::rolling::never(".", "infra-checker.log");

    tracing_subscriber::fmt()
        .with_writer(file)
        .with_ansi(false)
        .with_env_filter(EnvFilter::new("infra_checker=debug,bollard=warn"))
        .init();
}
