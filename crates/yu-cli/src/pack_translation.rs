//! `yu-cli pack-translation`:把 `translate.json` 离线预编译成 `.yusub`。
//!
//! 复用引擎的 `PatchSelection` / `PatchProfile` 与 `translation::load` 编码
//! 逻辑,保证打包产物与 `yu-cli run --patch <同一模式>` 直接装载 JSON 的
//! 结果一致;只跑数据装载,不启动 VM 或渲染器。

use std::path::PathBuf;

use yu_engine::patch::{PatchKind, PatchSelection};
use yu_engine::project::Project;
use yu_engine::translation;

use crate::args::ArgReader;
use crate::output;
use crate::{CliResult, Failure};

struct ParsedArgs {
    root: PathBuf,
    input: PathBuf,
    out: PathBuf,
    data: Option<PathBuf>,
    patch: PatchKind,
    script_key: Option<[u8; 4]>,
}

fn parse_args(tokens: Vec<String>) -> CliResult<ParsedArgs> {
    let mut args = ArgReader::new(tokens);
    let data = args.flag("data").map(PathBuf::from);
    let patch = match args.flag("patch") {
        Some(value) if !value.trim().is_empty() => {
            PatchKind::parse(&value).map_err(Failure::usage)?
        }
        _ => PatchKind::Auto,
    };
    let script_key = match args.flag("script-key") {
        Some(value) if !value.is_empty() => {
            Some(yu_engine::keys::ScriptKey::parse_hex(&value).map_err(Failure::usage)?)
        }
        _ => None,
    };
    let root = args.positional(0).ok_or_else(|| {
        Failure::usage(
            "用法: yu-cli pack-translation <project-root> <translate.json> [out.yusub] [...]",
        )
    })?;
    let input = args.positional_next().ok_or_else(|| {
        Failure::usage("缺少 <translate.json>;用法: yu-cli pack-translation <project-root> <translate.json> [out.yusub]")
    })?;
    let input_path = PathBuf::from(input);
    let out = match args.positional_next() {
        Some(path) => PathBuf::from(path),
        None => input_path
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .unwrap_or_else(|| std::path::Path::new("."))
            .join("translate.yusub"),
    };
    args.finish()?;
    Ok(ParsedArgs {
        root: PathBuf::from(root),
        input: input_path,
        out,
        data,
        patch,
        script_key,
    })
}

pub fn from_args(tokens: Vec<String>) -> CliResult<()> {
    let parsed = parse_args(tokens)?;
    if parsed
        .input
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("yusub"))
    {
        return Err(Failure::usage(format!(
            "输入 {} 已是 .yusub 文件;pack-translation 的输入应为 translate.json",
            parsed.input.display()
        )));
    }
    let input_bytes = std::fs::read(&parsed.input).map_err(|e| {
        Failure::runtime(format!("读翻译文件 {} 失败: {e}", parsed.input.display()))
    })?;
    if translation::is_yusub(&input_bytes) {
        return Err(Failure::usage(format!(
            "输入 {} 含 YUSUB 魔数(已是二进制预编译文件),请传入 translate.json",
            parsed.input.display()
        )));
    }

    let project = Project::discover(&parsed.root, parsed.data.as_deref())?;
    let profile = PatchSelection::new(parsed.patch).profile(&project)?;
    let key = project.resolve_script_key(parsed.script_key)?;
    let source = project.open_source()?;
    let aux = project.open_aux()?;

    let (bytes, report) = translation::pack_yusub(
        &input_bytes,
        &profile,
        source.as_ref(),
        Some(aux.as_ref()),
        key.bytes,
    )?;
    if let Some(parent) = parsed
        .out
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent).map_err(|e| {
            Failure::runtime(format!("创建输出目录 {} 失败: {e}", parent.display()))
        })?;
    }
    std::fs::write(&parsed.out, &bytes).map_err(|e| {
        Failure::runtime(format!("写 YUSUB 文件 {} 失败: {e}", parsed.out.display()))
    })?;

    output::line(format!(
        "yusub: codec={} input={} output={}",
        profile.text_default.as_str(),
        input_bytes.len(),
        bytes.len()
    ));
    output::line(format!("pack: {}", report.summary()));
    for warning in &report.warnings {
        output::line(format!("[warn] {warning}"));
    }
    output::line(format!("→ {}", parsed.out.display()));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(values: &[&str]) -> ParsedArgs {
        parse_args(values.iter().map(|v| (*v).to_string()).collect()).expect("args")
    }

    #[test]
    fn defaults_out_next_to_input_and_patch_auto() {
        let args = parsed(&["game", "out/translate.json"]);
        assert_eq!(args.root, PathBuf::from("game"));
        assert_eq!(args.input, PathBuf::from("out/translate.json"));
        assert_eq!(args.out, PathBuf::from("out/translate.yusub"));
        assert_eq!(args.patch, PatchKind::Auto);
        assert!(args.script_key.is_none());
    }

    #[test]
    fn explicit_out_and_flags_are_parsed_before_positionals() {
        let args = parsed(&[
            "game",
            "in.json",
            "pkg/t.yusub",
            "--patch",
            "gbk",
            "--data",
            "game/data",
            "--script-key",
            "01020304",
        ]);
        assert_eq!(args.out, PathBuf::from("pkg/t.yusub"));
        assert_eq!(args.patch, PatchKind::Gbk);
        assert_eq!(
            args.data.as_deref(),
            Some(std::path::Path::new("game/data"))
        );
        assert_eq!(args.script_key, Some([1, 2, 3, 4]));
    }

    #[test]
    fn missing_positionals_and_unknown_flags_fail() {
        assert!(parse_args(Vec::new()).is_err());
        assert!(parse_args(vec!["game".to_string()]).is_err());
        assert!(parse_args(vec![
            "game".to_string(),
            "in.json".to_string(),
            "--bogus".to_string(),
        ])
        .is_err());
    }
}
