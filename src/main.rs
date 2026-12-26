mod backup;
mod cache;
mod cli;
mod cloudflare;
mod config;
mod disk;
mod executor;
mod github;
mod host;
mod infisical;
mod registry;
mod secrets;
mod server;
mod setup;
mod state;
mod telegram;
mod tui;
mod update;
mod util;
mod vault;
mod web;

#[tokio::main]
async fn main() {
    if let Err(e) = cli::run().await {
        eprintln!("webhookr: {e:#}");
        std::process::exit(1);
    }
}
