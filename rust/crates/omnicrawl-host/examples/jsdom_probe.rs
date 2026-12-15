use omnicrawl_jsdom::Profile;

fn main() {
    let path = std::env::args().nth(1).expect("usage: jsdom_probe <html>");
    let html = std::fs::read_to_string(&path).expect("read");
    let profile = Profile::for_family("chrome").with_href("https://www.google.com/search?q=rust+lang&hl=en");
    let outcome = omnicrawl_jsdom::run_with_profile(&html, &profile);
    println!("scripts={} touched={} truncated={}", outcome.scripts, outcome.touched, outcome.truncated);
    println!("navigation={:?}", outcome.navigation);
    println!("cookie_writes={:?}", outcome.cookie_writes.iter().map(|s| &s[..s.len().min(120)]).collect::<Vec<_>>());
    for e in &outcome.errors { println!("error: {e}"); }
    println!("text len={} html len={}", outcome.text.len(), outcome.html.len());
    println!("text: {}", &outcome.text[..outcome.text.len().min(500)]);
}
