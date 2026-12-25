mod download;
mod kisskh;
mod live;
mod remote;
mod server;
mod store;
mod subs;

use download::Progress;
use std::{
    env,
    path::{Path, PathBuf},
    sync::atomic::Ordering::Relaxed,
    time::Duration,
};

fn parse_ep_id(arg: &str) -> Result<u64, String> {
    if let Ok(id) = arg.parse::<u64>() {
        return Ok(id);
    }
    if let Some(rest) = arg.split("ep=").nth(1) {
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if let Ok(id) = digits.parse::<u64>() {
            return Ok(id);
        }
    }
    Err(format!("Expected episode ID or kisskh URL, got: {arg}"))
}

async fn download_episode(client: &kisskh::Client, ep_id: u64, out: &Path, sample: bool) -> Result<(), String> {
    let progress = Progress::default();
    let work = download::episode(client, ep_id, out, &progress, sample);
    tokio::pin!(work);
    loop {
        tokio::select! {
            result = &mut work => {
                eprintln!();
                result?;
                eprintln!("Saved {}", out.display());
                return Ok(());
            }
            _ = tokio::time::sleep(Duration::from_millis(500)) => {
                let mb = |n: u64| n as f64 / (1024.0 * 1024.0);
                let (done, total) = (progress.done.load(Relaxed), progress.total.load(Relaxed));
                if total > 0 {
                    eprint!("\rDownloaded {:.1} of {:.1} MB", mb(done), mb(total));
                } else {
                    eprint!("\rDownloaded {:.1} MB", mb(done));
                }
            }
        }
    }
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() {
        eprintln!(
            "Usage:\n  fkorea search <query>\n  fkorea info <drama_id>\n  fkorea download <ep_id|url> [-o out.mp4] [--sample]\n  fkorea serve"
        );
        std::process::exit(1);
    }

    let client = match kisskh::Client::new() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("Error: {e}");
            std::process::exit(1);
        }
    };

    let res: Result<(), String> = match args[0].as_str() {
        "search" => match args.get(1) {
            Some(query) => match client.search(query).await {
                Ok(items) => {
                    for item in items {
                        println!("{} | {} ({} eps)", item.id, item.title, item.episodes_count);
                    }
                    Ok(())
                }
                Err(e) => Err(e.to_string()),
            },
            None => Err("Missing search query".to_string()),
        },
        "info" => match args.get(1).and_then(|s| s.parse::<u64>().ok()) {
            Some(id) => match client.drama(id).await {
                Ok(d) => {
                    println!("{} — {} ({} episodes)", d.id, d.title, d.episodes.len());
                    for ep in d.episodes.iter().take(10) {
                        println!("  ep {} -> id {}", ep.number, ep.id);
                    }
                    Ok(())
                }
                Err(e) => Err(e.to_string()),
            },
            None => Err("Missing drama_id".to_string()),
        },
        "download" => {
            let target = args.get(1).map(String::as_str).unwrap_or("");
            let ep_id = match parse_ep_id(target) {
                Ok(id) => id,
                Err(e) => {
                    eprintln!("Error: {e}");
                    std::process::exit(1);
                }
            };
            let sample = args.iter().any(|a| a == "--sample");
            let out = args
                .windows(2)
                .find(|w| w[0] == "-o")
                .map(|w| PathBuf::from(&w[1]))
                .unwrap_or_else(|| {
                    PathBuf::from(format!(
                        "{ep_id}{}.mp4",
                        if sample { "-sample" } else { "" }
                    ))
                });
            download_episode(&client, ep_id, &out, sample).await
        }
        "serve" => server::serve().await,
        other => Err(format!("Unknown command: {other}")),
    };

    if let Err(e) = res {
        eprintln!("Error: {e}");
        std::process::exit(1);
    }
}
