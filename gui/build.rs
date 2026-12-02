//! Makes sure the page's build folder exists, so a debug build of the server needs no npm. It then serves a page that
//! says the page is not built. A release build carries the page, so one without it fails rather than ship that.

fn main() {
    let dist = std::path::Path::new("web/dist");
    if let Err(error) = std::fs::create_dir_all(dist) {
        println!("cargo::error=could not create {}: {error}", dist.display());
    }
    println!("cargo::rerun-if-changed=web/dist");
    let release = std::env::var("PROFILE").is_ok_and(|profile| profile == "release");
    if release && !dist.join("index.html").is_file() {
        println!(
            "cargo::error=a release build carries the page, which is not built: run `npm ci && npm run build` in gui/web"
        );
    }
}
