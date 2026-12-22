//! Binary entry point.

// A large stack keeps clap's command-tree construction (about 30
// subcommands with globals, in a debug build) inside the default Windows
// main-thread limit. Tokio still owns the async work.
const MAIN_STACK_BYTES: usize = 16 * 1024 * 1024;

fn main() {
    let handle = std::thread::Builder::new()
        .name("mementofs-main".to_string())
        .stack_size(MAIN_STACK_BYTES)
        .spawn(|| {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("build the Tokio runtime");
            runtime.block_on(async {
                if let Err(error) = mementofs::cli::run().await {
                    eprintln!("mementofs: {error}");
                    std::process::exit(1);
                }
            });
        })
        .expect("spawn the main thread");

    if handle.join().is_err() {
        std::process::exit(1);
    }
}
