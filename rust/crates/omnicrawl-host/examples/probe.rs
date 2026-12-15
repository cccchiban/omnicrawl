//! 探针：用 `fetcher` 工具执行体抓一次页面。
//!
//! ```text
//! cargo run -p omnicrawl-host --example probe -- "<url>"
//! ```

use serde_json::{json, Map, Value};

use omnicrawl_host::tools::fetcher::{self, FetcherOptions};

fn main() {
    let url = std::env::args().nth(1).expect("用法：probe <url>");
    let mut map = Map::new();
    map.insert("urls".to_string(), Value::from(url));
    map.insert("parallel".to_string(), Value::from(false));
    map.insert("timeout".to_string(), json!(60));
    map.insert("max_chars".to_string(), json!(1500));
    let options = FetcherOptions {
        proxy: Some(String::new()),
        ..FetcherOptions::default()
    };
    let started = std::time::Instant::now();
    match fetcher::fetcher(&options, &map) {
        Ok(output) => println!("{output}"),
        Err(error) => println!("失败: {error}"),
    }
    println!("elapsed {:.1}s", started.elapsed().as_secs_f64());
}
