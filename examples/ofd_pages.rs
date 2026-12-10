//! Prints per-page OFD line/assets counts for the sample files given on the command line.
fn main() {
    for path in std::env::args().skip(1) {
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) => {
                println!("{path}: read error {error}");
                continue;
            }
        };
        match anydoc::formats::ofd::parse_pages(&bytes) {
            Ok(pages) => {
                println!("{}: {} page(s)", path.rsplit('/').next().unwrap_or(&path), pages.len());
                for page in pages {
                    let bytes: Vec<usize> = page.assets.iter().map(|a| a.bytes.len()).collect();
                    println!(
                        "  page {}: lines={} assets={:?}",
                        page.index,
                        page.lines.len(),
                        bytes
                    );
                }
            }
            Err(error) => println!("{path}: {error}"),
        }
    }
}
