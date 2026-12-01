//! 临时取证:按工程挂载顺序读一个虚拟路径并落盘。
//!   cargo run -p yu-vfs --example dump -- <game-root> <virtual-path> <out>
use std::path::PathBuf;

use yu_vfs::{ChecksumPolicy, Codec, Mount, YpfSource};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let root = PathBuf::from(&args[1]);
    let virt = &args[2];
    let out = PathBuf::from(&args[3]);
    let mut packs: Vec<PathBuf> = std::fs::read_dir(root.join("pac")).unwrap()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("ypf")))
        .collect();
    packs.sort_by_key(|p| {
        let name = p.file_name().unwrap().to_string_lossy().to_ascii_lowercase();
        if let Some(n) = name.strip_prefix("update").and_then(|s| s.strip_suffix(".ypf")) {
            (1, n.parse::<u32>().unwrap_or(99))
        } else if name == "update1.ypf" {
            (1, 1)
        } else {
            (0, 0)
        }
    });
    let mut mount = Mount::new(Codec::Cp932);
    for pack in packs {
        match YpfSource::open_with_policy(&pack, Codec::Cp932, ChecksumPolicy::Loose) {
            Ok(src) => {
                println!("mount {}", pack.display());
                mount.push(Box::new(src));
            }
            Err(error) => println!("skip {}: {}", pack.display(), error.detail),
        }
    }
    if virt.ends_with('/') {
        for entry in mount.list_path(virt.as_bytes()).expect("list") {
            println!("{:?} {:?} {:?}", entry.kind, String::from_utf8_lossy(&entry.name), entry.size);
        }
        return;
    }
    let data = mount.open_path(virt.as_bytes()).expect("read");
    println!("got {} bytes -> {}", data.len(), out.display());
    std::fs::write(out, &data).unwrap();
}
