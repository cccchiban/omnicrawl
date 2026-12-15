use serde_json::{json, Map, Value};
use omnicrawl_host::tools::fetcher::{fetch_batch, FetcherOptions};

fn main() {
    let url = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "https://www.google.com/search?q=rust+lang&hl=en".to_string());
    let mut map = Map::new();
    map.insert("urls".to_string(), Value::from(url));
    map.insert("parallel".to_string(), Value::from(false));
    map.insert("timeout".to_string(), json!(60));
    map.insert("max_html".to_string(), json!(true));
    map.insert("max_chars".to_string(), json!(200000));
    let options = FetcherOptions {
        proxy: Some(String::new()),
        ..FetcherOptions::default()
    };
    let batch = fetch_batch(&options, &map).expect("batch");
    for entry in &batch.entries {
        println!("error={:?} status={} final={}", entry.error, entry.status, entry.final_url);
        println!("len={}", entry.content.len());
        std::fs::write(
            r"D:\PythonProject\omnicrawl仓库\.omnicrawl\.agent_tmp\files\trace_out.html",
            &entry.content,
        )
        .ok();
    }
}
