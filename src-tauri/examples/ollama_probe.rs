//! Dev probe (items.id=1045): starts QR's own Ollama sidecar through the real
//! code, with no window and no account, so process ownership can be checked on
//! a real machine. Never shipped; no test runs it.
//!
//!   cargo build --example ollama_probe
//!   target/debug/examples/ollama_probe <resource_dir> <scratch_data_dir> [model...]
//!
//! Run the built exe itself, not `cargo run`: cargo holds a job object of its
//! own, which would change what the probe shows about process ownership.
//!
//! `<resource_dir>` holds `ollama/` as staged by `scripts/ollama/stage_ollama.py`
//! (`src-tauri/resources`). The data directory must be a scratch one. Each
//! model is pulled, asked for one reply and kept loaded. Then the probe waits:
//! press Enter to stop the sidecar the way the app does, or end this process
//! from outside to see that nothing it started survives.

use std::path::PathBuf;
use std::time::Duration;

use quietrabbit_lib::ollama_sidecar::{self, OllamaSidecar, OllamaSource};

fn main() {
    env_logger::Builder::from_env(
        env_logger::Env::default().default_filter_or("info,quietrabbit_lib=debug"),
    )
    .init();

    let mut args = std::env::args().skip(1);
    let (Some(resource_dir), Some(data_dir)) = (args.next(), args.next()) else {
        eprintln!("usage: ollama_probe <resource_dir> <scratch_data_dir> [model...]");
        std::process::exit(2);
    };
    let models: Vec<String> = args.collect();
    let data_dir = PathBuf::from(data_dir);
    if !data_dir.is_absolute() || data_dir.join("shared.db").exists() {
        eprintln!("the data directory must be an absolute path to a scratch directory");
        std::process::exit(2);
    }
    quietrabbit_lib::providers::utils::set_data_root(data_dir);

    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    runtime.block_on(run(PathBuf::from(resource_dir), models));
}

async fn run(resource_dir: PathBuf, models: Vec<String>) {
    let mut sidecar = OllamaSidecar::new();
    let startup = sidecar.ensure_available(&resource_dir).await;
    if startup.source != OllamaSource::Sidecar {
        eprintln!("the sidecar did not start (see the log above)");
        std::process::exit(1);
    }
    let base = format!("http://127.0.0.1:{}", ollama_sidecar::port());
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(3600))
        .build()
        .expect("http client");
    for model in &models {
        println!("pulling {model}");
        let pull = serde_json::json!({ "model": model, "stream": false });
        post(&client, &format!("{base}/api/pull"), &pull).await;
        let generate = serde_json::json!({
            "model": model, "prompt": "Say OK.", "stream": false, "keep_alive": "30m"
        });
        post(&client, &format!("{base}/api/generate"), &generate).await;
    }
    match client.get(format!("{base}/api/ps")).send().await {
        Ok(reply) => println!("loaded: {}", reply.text().await.unwrap_or_default()),
        Err(e) => println!("could not list the loaded models: {e}"),
    }

    println!(
        "ready: probe pid {}, sidecar at {base}. Press Enter to stop.",
        std::process::id()
    );
    let _ = tokio::task::spawn_blocking(|| std::io::stdin().read_line(&mut String::new())).await;
    sidecar.stop().await;
    println!("stopped");
}

async fn post(client: &reqwest::Client, url: &str, body: &serde_json::Value) {
    match client.post(url).json(body).send().await {
        Ok(reply) => {
            let status = reply.status();
            let text = reply.text().await.unwrap_or_default();
            let shown: String = text.chars().take(300).collect();
            println!("  {status} {shown}");
        }
        Err(e) => println!("  request failed: {e}"),
    }
}
