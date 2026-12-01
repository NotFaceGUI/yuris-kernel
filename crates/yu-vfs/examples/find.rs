//! 临时取证:在 YPF 里按名字子串找条目并落盘。
//!   cargo run -p yu-vfs --example find -- <pack.ypf> <substr> <out-dir>
use std::path::PathBuf;

use yu_vfs::ypf::YpfSource;
use yu_vfs::{ChecksumPolicy, Codec, DataSource};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let pack = PathBuf::from(&args[1]);
    let needle = args[2].to_ascii_lowercase();
    let out = PathBuf::from(&args[3]);
    std::fs::create_dir_all(&out).unwrap();
    let src = YpfSource::open_with_policy(&pack, Codec::Cp932, ChecksumPolicy::Loose).expect("open");
    println!("entries={}", src.entries().len());
    if needle == "*" {
        for entry in src.entries().iter().take(40) {
            println!("{} type={} csize={}", String::from_utf8_lossy(&entry.name), entry.file_type, entry.compressed_size);
        }
        return;
    }
    for entry in src.entries() {
        let name = String::from_utf8_lossy(&entry.name).to_ascii_lowercase();
        if !name.contains(&needle) {
            continue;
        }
        let bytes = src.open(&entry.normalized).expect("read");
        let safe = entry
            .name
            .iter()
            .map(|b| if b.is_ascii_alphanumeric() || *b == b'.' || *b == b'_' { *b as char } else { '_' })
            .collect::<String>();
        let dest = out.join(format!("{safe}_{}.bin", entry.compressed_size));
        std::fs::write(&dest, &bytes).unwrap();
        println!("{} {} -> {}", String::from_utf8_lossy(&entry.name), bytes.len(), dest.display());
    }
}
