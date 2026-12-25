use portfolio::batch::{self, Sources};
use portfolio::server::{AppState, router};
use portfolio::store;
use std::str::FromStr;
use std::{env, process::ExitCode, sync::Arc};
use tracing::{error, info};
use tracing_subscriber::filter::LevelFilter;

const USAGE: &str = "usage: portfolio --serve | --migrate | --batch";

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() -> ExitCode {
    let level = env::var("RUST_LOG")
        .ok()
        .and_then(|value| LevelFilter::from_str(&value).ok())
        .unwrap_or(LevelFilter::INFO);
    tracing_subscriber::fmt()
        .json()
        .with_max_level(level)
        .init();
    let args: Vec<String> = env::args().skip(1).collect();
    let result = match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["--serve"] => serve().await,
        ["--migrate"] => migrate().await,
        ["--batch"] => run_batch().await,
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            error!(%error, "portfolio failed");
            ExitCode::FAILURE
        }
    }
}

fn sources() -> Result<Sources, store::BoxError> {
    let http = batch::http_client(&env::var("USER_AGENT").unwrap_or_else(|_| {
        "portfolio/0.1 (+https://github.com/home-lab-ksera/portfolio)".into()
    }))?;
    Ok(Sources::from_env(http))
}

async fn migrate() -> Result<(), store::BoxError> {
    let pool = store::connect()?;
    store::migrate(&pool).await?;
    info!("migrations applied");
    Ok(())
}

async fn run_batch() -> Result<(), store::BoxError> {
    let pool = store::connect()?;
    store::migrate(&pool).await?;
    let report = batch::run_batch(&pool, &sources()?).await?;
    println!(
        "snapshots={} recurring_created={} failed=[{}]",
        report.snapshots,
        report.created_recurring,
        report.failed.join(", ")
    );
    if !report.failed.is_empty() {
        return Err(format!("failed to fetch: {}", report.failed.join(", ")).into());
    }
    Ok(())
}

async fn serve() -> Result<(), store::BoxError> {
    let pool = store::connect()?;
    let addr = env::var("LISTEN_ADDR").unwrap_or_else(|_| "0.0.0.0:3000".into());
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    info!(%addr, "listening");
    axum::serve(
        listener,
        router(AppState {
            pool,
            sources: Arc::new(sources()?),
        }),
    )
    .with_graceful_shutdown(async {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("signal");
        tokio::select! { _ = term.recv() => {}, _ = tokio::signal::ctrl_c() => {} }
    })
    .await?;
    Ok(())
}
