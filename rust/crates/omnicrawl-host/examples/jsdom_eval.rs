use omnicrawl_jsdom::Profile;

fn main() {
    let path = std::env::args().nth(1).expect("usage: jsdom_eval <js-file>");
    let body = std::fs::read_to_string(&path).expect("read");
    let html = format!("<html><head></head><body><script>{}</script></body></html>", body.replace("</script>", "<\\/script>"));
    let profile = Profile::for_family("chrome").with_href("https://www.google.com/search?q=rust+lang&hl=en");
    let outcome = omnicrawl_jsdom::run_with_profile(&html, &profile);
    println!("scripts={} touched={} truncated={}", outcome.scripts, outcome.touched, outcome.truncated);
    println!("navigation={:?}", outcome.navigation);
    for e in &outcome.errors { println!("error: {e}"); }
    println!("cookie_writes={}", outcome.cookie_writes.len());
    for c in &outcome.cookie_writes { println!("cookie: {}", &c[..c.len().min(200)]); }
}
