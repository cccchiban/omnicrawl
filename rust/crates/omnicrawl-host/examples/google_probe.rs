use std::time::Duration;

use omnicrawl_host::tools::tls_transport::TlsWebTransport;
use omnicrawl_host::tools::web_transport::{WebRequest, WebTransport};

fn main() {
    let url = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "https://www.google.com/search?q=rust+lang&hl=en".to_string());
    let family = std::env::args().nth(2).unwrap_or_else(|| "chrome".to_string());
    let transport = TlsWebTransport::new();
    let headers = transport.navigation_headers("ignored", Some(family.as_str()));
    println!("sent headers: {headers:#?}");
    let mut request = WebRequest::new(url.clone(), headers, Duration::from_secs(30));
    request.impersonate = Some(family.clone());
    match transport.send(&request) {
        Ok(response) => {
            println!("status {}", response.status);
            println!("final {}", response.final_url);
            for (name, value) in &response.headers {
                println!("h {name}: {value}");
            }
            let text = response.text();
            println!("len {}", text.len());
            println!("{}", &text.chars().take(1500).collect::<String>());
        }
        Err(error) => println!("error {:?} {}", error.kind, error.message),
    }
}
