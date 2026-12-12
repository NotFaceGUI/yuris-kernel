//! `yu-cli unpack`:把工程数据入口(封包 + 散盘叠层)按原目录树拆到本地。
//!
//! 目的是给人和 AI 一条**只读、可复核**的数据通道:拆出来的就是引擎实际
//! 读到的字节(已按官方挂载规则合并),不会改游戏目录,也不执行任何脚本。
//! `--list` 只列虚拟路径与大小,适合先摸清包结构;`--path` 只拆一个子树。

use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use yu_engine::project::{json_escape, Project};
use yu_format::Codec as TextCodec;
use yu_vfs::{Codec as PathCodec, DataSource, EntryKind, LookupKey};

use crate::args::ArgReader;
use crate::output;
use crate::{CliResult, Failure};

struct ParsedArgs {
    root: String,
    out_dir: Option<PathBuf>,
    data: Option<String>,
    path: String,
    name_codec: TextCodec,
    force: bool,
}

fn parse_name_codec(value: Option<String>) -> CliResult<TextCodec> {
    let Some(value) = value else {
        return Ok(TextCodec::Cp932);
    };
    let lowered = value.trim().to_ascii_lowercase();
    TextCodec::ALL
        .iter()
        .copied()
        .find(|codec| codec.as_str() == lowered)
        .ok_or_else(|| {
            Failure::usage(format!(
                "--name-codec 只接受 {};收到 `{value}`",
                TextCodec::ALL
                    .iter()
                    .map(|codec| codec.as_str())
                    .collect::<Vec<_>>()
                    .join("|")
            ))
        })
}

fn parse_args(tokens: Vec<String>) -> CliResult<ParsedArgs> {
    let mut args = ArgReader::new(tokens);
    // 先解析全部旗标,避免 `--data` 的取值被当成 out-dir。
    let data = args.flag("data");
    let path = args.flag("path").unwrap_or_default();
    let name_codec = parse_name_codec(args.flag("name-codec"))?;
    let force = args.switch("force");
    let list_flag = args.switch("list");
    let root = args.positional(0).ok_or_else(|| {
        Failure::usage(
            "用法: yu-cli unpack <project-root> [out-dir] [--path VIRTUAL] \
             [--data PATH] [--name-codec cp932|gbk|big5|cp949|cp1252|utf8] \
             [--list] [--force]",
        )
    })?;
    let out_dir = args.positional_next().map(PathBuf::from);
    args.finish()?;
    // 省略 out-dir 或显式 --list = 只读探路,不落盘。
    let list = list_flag || out_dir.is_none();
    let out_dir = if list { None } else { out_dir };
    Ok(ParsedArgs {
        root,
        out_dir,
        data,
        path,
        name_codec,
        force,
    })
}

#[derive(Default)]
struct Stats {
    files: u64,
    dirs: u64,
    bytes: u64,
    failed: u64,
    skipped: u64,
    listed: u64,
}

struct Manifest {
    writer: Option<BufWriter<File>>,
}

impl Manifest {
    fn record(
        &mut self,
        virtual_path: &str,
        kind: &str,
        size: Option<u64>,
        target: Option<&Path>,
        status: &str,
    ) {
        let Some(writer) = self.writer.as_mut() else {
            return;
        };
        let target = target
            .map(|path| format!("\"{}\"", json_escape(&path.to_string_lossy())))
            .unwrap_or_else(|| "null".to_string());
        let size = size.map_or_else(|| "null".to_string(), |value| value.to_string());
        let _ = writeln!(
            writer,
            "{{\"path\":\"{}\",\"kind\":\"{kind}\",\"size\":{size},\"target\":{target},\"status\":\"{status}\"}}",
            json_escape(virtual_path)
        );
    }
}

/// 把包内组件变成 Windows/Unix 都安全的单级文件名。
///
/// 只做“落盘安全”归一;原始虚拟路径始终写进 manifest,便于反查。
fn safe_component(name: &str) -> Option<String> {
    let mut out = String::with_capacity(name.len());
    for ch in name.chars() {
        match ch {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => out.push('_'),
            ch if ch.is_control() => out.push('_'),
            ch => out.push(ch),
        }
    }
    let trimmed = out.trim_end_matches([' ', '.']);
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return None;
    }
    let stem = trimmed
        .split('.')
        .next()
        .unwrap_or(trimmed)
        .trim_start()
        .to_ascii_uppercase();
    let reserved = matches!(
        stem.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    );
    Some(if reserved {
        format!("_{trimmed}")
    } else {
        trimmed.to_string()
    })
}

fn decode_name(bytes: &[u8], codec: TextCodec) -> String {
    codec
        .decode(bytes, bytes)
        .unwrap_or_else(|_| String::from_utf8_lossy(bytes).into_owned())
}

fn display_key(key: &LookupKey, codec: TextCodec) -> String {
    key.components()
        .iter()
        .map(|component| decode_name(component, codec))
        .collect::<Vec<_>>()
        .join("/")
}

fn encode_virtual_path(path: &str, codec: TextCodec) -> Vec<u8> {
    // UTF-8 本地化构建的路径本身就是 UTF-8;其它码页按名字码表编码。
    if codec == TextCodec::Utf8 {
        path.as_bytes().to_vec()
    } else {
        codec.encode_lossy(path, path.as_bytes())
    }
}

fn child_key(parent: &LookupKey, name: &[u8]) -> CliResult<LookupKey> {
    let mut raw = parent.as_bytes().to_vec();
    if !raw.is_empty() {
        raw.push(b'/');
    }
    raw.extend_from_slice(name);
    LookupKey::new(&raw, PathCodec::Cp932)
        .map_err(|error| Failure::runtime(format!("构造虚拟路径失败: {error}")))
}

fn list_target_name(name: &[u8], codec: TextCodec) -> CliResult<String> {
    let decoded = decode_name(name, codec);
    safe_component(&decoded).ok_or_else(|| {
        Failure::runtime(format!(
            "包内条目名无法安全落盘: {}",
            String::from_utf8_lossy(name)
        ))
    })
}

fn write_file(
    source: &dyn DataSource,
    key: &LookupKey,
    virtual_path: &str,
    target: &Path,
    force: bool,
    stats: &mut Stats,
    manifest: &mut Manifest,
    errors: &mut Vec<String>,
) {
    let data = match source.open(key) {
        Ok(data) => data,
        Err(error) => {
            stats.failed += 1;
            if errors.len() < 100 {
                errors.push(format!("{virtual_path}: 读取失败: {error}"));
            }
            manifest.record(virtual_path, "file", None, Some(target), "read-error");
            return;
        }
    };
    if target.exists() && !force {
        stats.skipped += 1;
        manifest.record(
            virtual_path,
            "file",
            Some(data.len() as u64),
            Some(target),
            "exists",
        );
        return;
    }
    if let Some(parent) = target.parent() {
        if let Err(error) = fs::create_dir_all(parent) {
            stats.failed += 1;
            if errors.len() < 100 {
                errors.push(format!("{virtual_path}: 建目录失败: {error}"));
            }
            manifest.record(
                virtual_path,
                "file",
                Some(data.len() as u64),
                Some(target),
                "mkdir-error",
            );
            return;
        }
    }
    let mut options = OpenOptions::new();
    options.write(true).create(true);
    if force {
        options.truncate(true);
    } else {
        options.create_new(true);
    }
    match options.open(target) {
        Ok(mut file) => match file.write_all(&data) {
            Ok(()) => {
                stats.files += 1;
                stats.bytes += data.len() as u64;
                manifest.record(
                    virtual_path,
                    "file",
                    Some(data.len() as u64),
                    Some(target),
                    "ok",
                );
            }
            Err(error) => {
                stats.failed += 1;
                if errors.len() < 100 {
                    errors.push(format!("{virtual_path}: 写入失败: {error}"));
                }
                manifest.record(
                    virtual_path,
                    "file",
                    Some(data.len() as u64),
                    Some(target),
                    "write-error",
                );
            }
        },
        Err(error) => {
            stats.failed += 1;
            if errors.len() < 100 {
                errors.push(format!("{virtual_path}: 创建文件失败: {error}"));
            }
            manifest.record(
                virtual_path,
                "file",
                Some(data.len() as u64),
                Some(target),
                "create-error",
            );
        }
    }
}

fn walk(
    source: &dyn DataSource,
    key: &LookupKey,
    rel: &Path,
    out_dir: Option<&Path>,
    codec: TextCodec,
    force: bool,
    stats: &mut Stats,
    manifest: &mut Manifest,
    errors: &mut Vec<String>,
) -> CliResult<()> {
    let entries = source.list(key).map_err(|error| {
        Failure::runtime(format!("列目录 {} 失败: {error}", display_key(key, codec)))
    })?;
    for entry in entries {
        let name = match list_target_name(&entry.name, codec) {
            Ok(name) => name,
            Err(error) => {
                stats.skipped += 1;
                if errors.len() < 100 {
                    errors.push(error.message);
                }
                continue;
            }
        };
        let child = child_key(key, &entry.name)?;
        let child_rel = rel.join(&name);
        let virtual_path = display_key(&child, codec);
        match entry.kind {
            EntryKind::Dir => {
                stats.dirs += 1;
                let target = out_dir.map(|root| root.join(&child_rel));
                let mut status = if out_dir.is_some() { "ok" } else { "listed" };
                if let Some(target) = target.as_deref() {
                    if let Err(error) = fs::create_dir_all(target) {
                        stats.failed += 1;
                        status = "mkdir-error";
                        if errors.len() < 100 {
                            errors.push(format!("{virtual_path}: 建目录失败: {error}"));
                        }
                    }
                }
                manifest.record(&virtual_path, "dir", None, target.as_deref(), status);
                if status == "ok" || out_dir.is_none() {
                    if let Err(error) = walk(
                        source, &child, &child_rel, out_dir, codec, force, stats, manifest, errors,
                    ) {
                        // 单个子树失败不应中断整棵树;记录后继续。
                        stats.failed += 1;
                        if errors.len() < 100 {
                            errors.push(error.message);
                        }
                    }
                }
            }
            EntryKind::File => {
                if out_dir.is_none() {
                    stats.listed += 1;
                }
                let target = out_dir.map(|root| root.join(&child_rel));
                if let Some(target) = target.as_deref() {
                    write_file(
                        source,
                        &child,
                        &virtual_path,
                        target,
                        force,
                        stats,
                        manifest,
                        errors,
                    );
                } else {
                    manifest.record(&virtual_path, "file", entry.size, None, "listed");
                    output::line(format!(
                        "file\t{}\t{}",
                        entry
                            .size
                            .map_or_else(|| "-".to_string(), |size| size.to_string()),
                        virtual_path
                    ));
                }
            }
        }
    }
    Ok(())
}

pub fn from_args(tokens: Vec<String>) -> CliResult<()> {
    let ParsedArgs {
        root,
        out_dir,
        data,
        path,
        name_codec,
        force,
    } = parse_args(tokens)?;
    let project = Project::discover(Path::new(&root), data.as_deref().map(Path::new))?;
    let source = project.open_source()?;

    let encoded = encode_virtual_path(&path, name_codec);
    let key = LookupKey::new(&encoded, PathCodec::Cp932)
        .map_err(|error| Failure::runtime(format!("虚拟路径 `{path}` 非法: {error}")))?;

    if let Some(out) = out_dir.as_deref() {
        if out.exists() {
            if !out.is_dir() {
                return Err(Failure::usage(format!(
                    "out-dir 已存在且不是目录: {}",
                    out.display()
                )));
            }
            let non_empty = fs::read_dir(out)
                .map_err(|error| {
                    Failure::runtime(format!("读 out-dir {} 失败: {error}", out.display()))
                })?
                .next()
                .is_some();
            if non_empty && !force {
                return Err(Failure::usage(format!(
                    "out-dir 非空: {};确认覆盖请加 --force",
                    out.display()
                )));
            }
        } else {
            fs::create_dir_all(out).map_err(|error| {
                Failure::runtime(format!("创建 out-dir {} 失败: {error}", out.display()))
            })?;
        }
    }

    let manifest_path = out_dir
        .as_ref()
        .map(|out| out.join("unpack-manifest.jsonl"));
    let writer = match manifest_path.as_deref() {
        Some(path) => Some(BufWriter::new(File::create(path).map_err(|error| {
            Failure::runtime(format!("创建 manifest {} 失败: {error}", path.display()))
        })?)),
        None => None,
    };
    let mut manifest = Manifest { writer };
    let mut stats = Stats::default();
    let mut errors = Vec::new();

    // `--path` 可以指向目录,也可以直接指向一个文件;先试目录。
    match source.list(&key) {
        Ok(_) => walk(
            source.as_ref(),
            &key,
            Path::new(""),
            out_dir.as_deref(),
            name_codec,
            force,
            &mut stats,
            &mut manifest,
            &mut errors,
        )?,
        Err(list_error) => {
            let data = source.open(&key).map_err(|open_error| {
                Failure::runtime(format!(
                    "`{path}` 既不是目录({list_error})也不是文件({open_error})"
                ))
            })?;
            if let Some(out) = out_dir.as_deref() {
                let file_name = key
                    .file_name()
                    .map(|name| decode_name(name, name_codec))
                    .and_then(|name| safe_component(&name))
                    .unwrap_or_else(|| "entry.bin".to_string());
                let target = out.join(file_name);
                write_file(
                    source.as_ref(),
                    &key,
                    &display_key(&key, name_codec),
                    &target,
                    force,
                    &mut stats,
                    &mut manifest,
                    &mut errors,
                );
            } else {
                stats.listed = 1;
                output::line(format!(
                    "file\t{}\t{}",
                    data.len(),
                    display_key(&key, name_codec)
                ));
                manifest.record(
                    &display_key(&key, name_codec),
                    "file",
                    Some(data.len() as u64),
                    None,
                    "listed",
                );
            }
        }
    }

    if let Some(writer) = manifest.writer.as_mut() {
        writer.flush().ok();
    }

    let summary = format!(
        "{{\"schema\":\"yuris-unpack-1\",\"root\":\"{}\",\"source\":\"{}\",\"path\":\"{}\",\
         \"out\":{},\"name_codec\":\"{}\",\"listed\":{},\"files\":{},\"dirs\":{},\
         \"bytes\":{},\"skipped\":{},\"failed\":{},\"errors\":[{}]}}",
        json_escape(&root),
        json_escape(source.source_name()),
        json_escape(&path),
        out_dir
            .as_deref()
            .map(|out| format!("\"{}\"", json_escape(&out.to_string_lossy())))
            .unwrap_or_else(|| "null".to_string()),
        name_codec.as_str(),
        stats.listed,
        stats.files,
        stats.dirs,
        stats.bytes,
        stats.skipped,
        stats.failed,
        errors
            .iter()
            .map(|error| format!("\"{}\"", json_escape(error)))
            .collect::<Vec<_>>()
            .join(",")
    );
    if let Some(out) = out_dir.as_deref() {
        let summary_path = out.join("unpack-summary.json");
        fs::write(&summary_path, format!("{summary}\n")).map_err(|error| {
            Failure::runtime(format!("写 {} 失败: {error}", summary_path.display()))
        })?;
        output::line(format!(
            "unpack: files={} dirs={} bytes={} skipped={} failed={}",
            stats.files, stats.dirs, stats.bytes, stats.skipped, stats.failed
        ));
        output::line(format!("→ {}", out.display()));
        output::line(format!(
            "manifest: {}",
            out.join("unpack-manifest.jsonl").display()
        ));
        output::line(format!("summary: {}", summary_path.display()));
    } else {
        output::line(format!(
            "unpack --list: files={} dirs={}",
            stats.listed, stats.dirs
        ));
    }
    for error in errors.iter().take(20) {
        output::line(format!("[error] {error}"));
    }
    if errors.len() > 20 {
        output::line(format!("[error] ... {} more", errors.len() - 20));
    }
    if stats.failed > 0 {
        return Err(Failure::runtime(format!(
            "unpack 有 {} 项失败;详见 manifest",
            stats.failed
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_component_strips_windows_unsafe_chars() {
        assert_eq!(safe_component("a:b*c?.txt").as_deref(), Some("a_b_c_.txt"));
        assert_eq!(safe_component("..").as_deref(), None);
        assert_eq!(safe_component(" CON ").as_deref(), Some("_ CON"));
    }

    #[test]
    fn safe_component_keeps_japanese_names() {
        assert_eq!(
            safe_component("キャラ名定義.txt").as_deref(),
            Some("キャラ名定義.txt")
        );
    }
}
