use depwarden::app::App;
use loco_rs::cli;
use migration::Migrator;

#[tokio::main]
async fn main() {
    // Print errors (including the startup guards) via `Display` for a clean,
    // operator-friendly message rather than the default `{:?}` debug output.
    if let Err(err) = cli::main::<App, Migrator>().await {
        eprintln!("{err}");
        std::process::exit(1);
    }
}
