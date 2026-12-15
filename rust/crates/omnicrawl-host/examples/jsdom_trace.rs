use omnicrawl_jsdom::{HttpRequest, HttpResponse, HttpSource, Profile};

struct NoNet;

impl HttpSource for NoNet {
    fn send(&self, request: &HttpRequest) -> Result<HttpResponse, String> {
        eprintln!("HTTP {}", request.url);
        Err(format!("blocked {}", request.url))
    }
}

fn main() {
    let path = std::env::args().nth(1).expect("usage: jsdom_trace <html>");
    let html = std::fs::read_to_string(&path).expect("read");
    let profile =
        Profile::for_family("chrome").with_href("https://www.google.com/search?q=rust+lang&hl=en");
    let net = NoNet;
    let outcome = omnicrawl_jsdom::run_with_sources(&html, &profile, None, Some(&net));
    println!(
        "scripts={} touched={} truncated={}",
        outcome.scripts, outcome.touched, outcome.truncated
    );
    println!("navigation={:?}", outcome.navigation);
    for e in &outcome.errors {
        println!("error: {e}");
    }
    println!("cookie_writes={}", outcome.cookie_writes.len());
    for c in &outcome.cookie_writes {
        println!("cookie: {}", &c[..c.len().min(200)]);
    }
    println!("text len={} html len={}", outcome.text.len(), outcome.html.len());
}
