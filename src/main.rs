//! Binary entry point.

#[tokio::main]
async fn main() {
    if let Err(error) = mementofs::cli::run().await {
        eprintln!("mementofs: {error}");
        std::process::exit(1);
    }
}
