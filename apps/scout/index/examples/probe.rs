//! Print what the installed Everything returns for raw Everything syntax: one row per result with the folder
//! flag and modified time. For investigating oracle differences.
//!
//! `cargo run -p scout-index --example probe -- "<everything query>" [cap]`
fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let query = args.next().unwrap_or_default();
    let cap = args.next().map_or(Ok(50), |c| c.parse())?;
    let pool = scout::everything::query(&query, cap)?;
    println!("{} total", pool.total);
    for f in pool.files {
        let kind = if f.attributes & scout::DIRECTORY_ATTRIBUTE != 0 {
            "dir "
        } else {
            "file"
        };
        println!("{kind} {:?} {}", f.modified, f.path);
    }
    Ok(())
}
