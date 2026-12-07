//! UniversalInjectorFramework(UIF)数据层适配。
//!
//! **识别特征**(不按游戏名):
//! - 从工程根向上查找 `uif_config.json`(优先)或 `uif_config.dat`;
//! - `.dat` 是 UIF 的 BSON 导出格式,字节先逐字节 XOR 0xFF;
//! - 顶层含 UIF 已知 feature 键(`injector` / `character_substitution` /
//!   `text_processor` / `font_manager` / `window_manager` …)。
//!
//! 支持 UIF 对**数据/渲染**的影响,不执行代理 DLL 注入:
//! - `character_substitution` 与 `text_processor.rules[replace_chars]` → 逐字映射;
//! - `replace_full_string` / `replace_substring` / `overwrite` → 整串规则;
//! - `tunnel_decoder` / `text_processor.use_tunnel_decoder` → SJIS 隧道表;
//! - `font_manager.resource_files` + `spoof_creation` → 补丁字体(可强制);
//! - `window_manager.overwrite_title` → 窗口标题。
//!
//! 明确识别但不在数据层模拟的 feature:`file_monitor`(文件重定向)、
//! `memory_patcher`(进程内存补丁)、`custom_feature`(自定义 DLL)、
//! `locale_emulator`(系统区域设置)。这些会在日志里显式告警。
//! `replace_regex` 也需要正则引擎,当前显式跳过。
//!
//! UIF README: <https://github.com/AtomCrafty/UniversalInjectorFramework>

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use yu_format::text::{CharMap, TextRule, TextTransform, TunnelTable};

use crate::json::{self, Value};
use crate::patch::PatchFont;
use crate::project::Project;
use crate::Failure;

/// UIF 顶层 feature 键(injector.cpp 的 initialize_feature 列表)。
const UIF_KEYS: &[&str] = &[
    "injector",
    "allocate_console",
    "start_suspended",
    "character_substitution",
    "text_processor",
    "file_monitor",
    "font_manager",
    "locale_emulator",
    "window_manager",
    "memory_patcher",
    "play_timer",
    "custom_feature",
    "tunnel_decoder",
];

/// 文本绘制/测量 API(渲染 sink,小写)。
const RENDER_APIS: &[&str] = &[
    "isdbcsleadbyte",
    "isdbcsleadbyteex",
    "multibytetowidechar",
    "getglyphoutlinea",
    "getglyphoutlinew",
    "gettextextentexpointa",
    "gettextextentexpointw",
    "gettextextentpoint32a",
    "gettextextentpoint32w",
    "gettextextentpointa",
    "gettextextentpointw",
    "textouta",
    "textoutw",
    "exttextouta",
    "exttextoutw",
    "drawtexta",
    "drawtextw",
    "drawtextexa",
    "drawtextexw",
    "graystringa",
    "graystringw",
    "tabbedtextouta",
    "tabbedtextoutw",
];

/// 宿主 UI(对话框/菜单/窗口标题)API(UI sink,小写)。
const UI_APIS: &[&str] = &[
    "appendmenua",
    "appendmenuw",
    "insertmenua",
    "insertmenuw",
    "insertmenuitema",
    "insertmenuitemw",
    "modifymenua",
    "modifymenuw",
    "setmenuiteminfoa",
    "setmenuiteminfow",
    "setdlgitemtexta",
    "setdlgitemtextw",
    "messageboxa",
    "messageboxw",
    "messageboxexa",
    "messageboxexw",
    "messageboxindirecta",
    "messageboxindirectw",
    "defwindowproca",
    "defwindowprocw",
    "defdlgproca",
    "defdlgprocw",
    "nccreate",
    "settext",
];

/// UIF `default_api_sets`(text_processor.hooks.cpp)。
const DEFAULT_API_SETS: &[(&str, &[&str])] = &[
    ("getglyphoutline", &["getglyphoutlinea", "getglyphoutlinew"]),
    (
        "gettextextentexpoint",
        &["gettextextentexpointa", "gettextextentexpointw"],
    ),
    (
        "gettextextentpoint32",
        &["gettextextentpoint32a", "gettextextentpoint32w"],
    ),
    (
        "gettextextentpoint",
        &["gettextextentpointa", "gettextextentpointw"],
    ),
    ("textout", &["textouta", "textoutw"]),
    ("exttextout", &["exttextouta", "exttextoutw"]),
    ("appendmenu", &["appendmenua", "appendmenuw"]),
    ("insertmenu", &["insertmenua", "insertmenuw"]),
    ("insertmenuitem", &["insertmenuitema", "insertmenuitemw"]),
    ("modifymenu", &["modifymenua", "modifymenuw"]),
    ("setmenuiteminfo", &["setmenuiteminfoa", "setmenuiteminfow"]),
    ("setdlgitemtext", &["setdlgitemtexta", "setdlgitemtextw"]),
    ("drawtext", &["drawtexta", "drawtextw"]),
    ("drawtextex", &["drawtextexa", "drawtextexw"]),
    ("graystring", &["graystringa", "graystringw"]),
    ("tabbedtextout", &["tabbedtextouta", "tabbedtextoutw"]),
    ("messagebox", &["messageboxa", "messageboxw"]),
    ("messageboxex", &["messageboxexa", "messageboxexw"]),
    (
        "messageboxindirect",
        &["messageboxindirecta", "messageboxindirectw"],
    ),
    // 源码里 @MSG 只包含窗口创建/SetText 两条消息。
    ("msg", &["nccreate", "settext"]),
];

/// 解析后的 UIF 配置。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UifProfile {
    /// 渲染文本的规则(按配置顺序;含 ReplaceChars 与整串规则)。
    pub render: TextTransform,
    /// 宿主 UI(标题/对话框/菜单)的规则。
    pub ui: TextTransform,
    /// 字体管理器选中的补丁字体。
    pub font: Option<PatchFont>,
    /// `window_manager.overwrite_title`。
    pub window_title: Option<String>,
    /// UIF 的 SJIS 隧道表。
    pub tunnel: Option<TunnelTable>,
    /// `text_processor.conversion_codepage`(默认 932)。
    pub conversion_codepage: u32,
    /// 识别/解析证据。
    pub evidence: Vec<String>,
}

impl UifProfile {
    #[must_use]
    pub fn summary(&self) -> String {
        format!(
            "render_rules={} ui_rules={} font={} title={} tunnel={} codepage={}",
            self.render.rules.len(),
            self.ui.rules.len(),
            self.font
                .as_ref()
                .map_or_else(|| "-".to_string(), |f| f.path.display().to_string()),
            self.window_title.as_deref().unwrap_or("-"),
            self.tunnel.is_some(),
            self.conversion_codepage
        )
    }

    /// 对宿主 UI 字符串应用 UIF 规则。
    #[must_use]
    pub fn apply_ui(&self, text: &str) -> String {
        if self.ui.is_empty() {
            text.to_string()
        } else {
            self.ui.apply(text)
        }
    }
}

/// 检测并解析 UIF 配置。`None` = 没有 UIF 特征。
pub fn detect(project: &Project) -> Result<Option<UifProfile>, Failure> {
    let root = project.root();
    let Some((path, value)) = load_config(root)? else {
        return Ok(None);
    };
    parse_profile(&path, root, &value)
}

/// 从工程根向上找配置(UIF 的 proxy DLL 也从自身目录向上找)。
fn load_config(root: &Path) -> Result<Option<(PathBuf, Value)>, Failure> {
    let mut dir = Some(root);
    while let Some(current) = dir {
        let json_path = current.join("uif_config.json");
        if json_path.is_file() {
            let text = std::fs::read_to_string(&json_path)
                .map_err(|e| Failure::runtime(format!("读 {} 失败: {e}", json_path.display())))?;
            // UIF 用 nlohmann `ignore_comments=true` 解析,且常见 UTF-8 BOM;
            // 内核的 JSON 解析器是严格模式,先去掉 BOM 与注释再交给它。
            let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
            let text = strip_json_comments(text);
            let value = json::parse(&text)
                .map_err(|e| Failure::runtime(format!("uif_config.json 解析失败: {e}")))?;
            return Ok(Some((json_path, value)));
        }
        let dat_path = current.join("uif_config.dat");
        if dat_path.is_file() {
            let bytes = std::fs::read(&dat_path)
                .map_err(|e| Failure::runtime(format!("读 {} 失败: {e}", dat_path.display())))?;
            let value = parse_bson(&bytes)
                .map_err(|e| Failure::runtime(format!("uif_config.dat(BSON)解析失败: {e}")))?;
            return Ok(Some((dat_path, value)));
        }
        dir = current.parent();
    }
    Ok(None)
}

/// 去掉 JSON 的 `//` 行注释与 `/* */` 块注释;字符串内的 `//` 原样保留。
fn strip_json_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut in_string = false;
    let mut escaped = false;
    while let Some(ch) = chars.next() {
        if in_string {
            out.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        if ch == '"' {
            in_string = true;
            out.push(ch);
            continue;
        }
        if ch == '/' {
            match chars.peek().copied() {
                Some('/') => {
                    chars.next();
                    for next in chars.by_ref() {
                        if next == '\n' {
                            out.push('\n');
                            break;
                        }
                    }
                    continue;
                }
                Some('*') => {
                    chars.next();
                    // 块注释替换成一个空格,避免把相邻 token 粘在一起。
                    out.push(' ');
                    let mut prev = '\0';
                    for next in chars.by_ref() {
                        if prev == '*' && next == '/' {
                            break;
                        }
                        prev = next;
                    }
                    continue;
                }
                _ => {}
            }
        }
        out.push(ch);
    }
    out
}

fn parse_profile(path: &Path, root: &Path, value: &Value) -> Result<Option<UifProfile>, Failure> {
    let object = value
        .as_object()
        .ok_or_else(|| Failure::runtime("UIF 配置顶层必须是对象(识别特征)"))?;
    if !UIF_KEYS.iter().any(|key| object.contains_key(*key)) {
        log::debug!(
            target: "yu-engine::uif",
            "[uif] {} 不含任何 UIF 顶层键,按普通 JSON 忽略",
            path.display()
        );
        return Ok(None);
    }
    if object
        .get("injector")
        .and_then(|v| v.get("enable"))
        .and_then(Value::as_bool)
        == Some(false)
    {
        log::info!(
            target: "yu-engine::uif",
            "[uif] injector.enable=false;跳过 UIF 适配"
        );
        return Ok(None);
    }

    let mut evidence = vec![format!("uif: {}", path.display())];
    let mut render = TextTransform::default();
    let mut ui = TextTransform::default();

    // 0) text_processor 的 API 掩码(自定义 api_sets 优先于默认名)。
    let text_processor = object.get("text_processor").filter(|s| enabled(s));
    let custom_sets = text_processor
        .map(|tp| parse_custom_api_sets(tp, &mut evidence))
        .unwrap_or_default();
    let enabled_apis = text_processor
        .and_then(|tp| tp.get("enabled_apis"))
        .map(|v| parse_api_mask(Some(v), &custom_sets, &mut evidence))
        .unwrap_or(ApiMask::All);

    // 1) 旧版 character_substitution:只 hook TextOut/GetGlyphOutline,
    //    在 UIF 初始化顺序里先于 text_processor 执行。
    if let Some(section) = object.get("character_substitution") {
        if enabled(section) {
            if let Some(map) = char_map_lenient(
                section.get("source_characters").and_then(Value::as_str),
                section.get("target_characters").and_then(Value::as_str),
                "character_substitution",
            ) {
                evidence.push(format!("uif: character_substitution {} pairs", map.len()));
                render.rules.push(TextRule::ReplaceChars(map));
            }
        }
    }

    // 2) text_processor:规则按配置顺序落到 render/ui 两条 sink。
    let mut conversion_codepage = 932u32;
    let mut use_tunnel = false;
    let mut tunnel_mapping: Option<String> = None;
    if let Some(section) = text_processor {
        conversion_codepage = section
            .get("conversion_codepage")
            .and_then(Value::as_u64)
            .unwrap_or(932) as u32;
        if conversion_codepage != 932 {
            log::warn!(
                target: "yu-engine::uif",
                "[uif] text_processor.conversion_codepage={conversion_codepage};内核按当前 --patch/自动识别解码,\
                 请确保编码路线与该 code page 一致(如 936 用 --patch gbk)"
            );
            evidence.push(format!("uif: conversion_codepage={conversion_codepage}"));
        }
        use_tunnel = section.get("use_tunnel_decoder").and_then(Value::as_bool) == Some(true);
        if use_tunnel && conversion_codepage != 932 {
            log::warn!(
                target: "yu-engine::uif",
                "[uif] text_processor.use_tunnel_decoder 需要 conversion_codepage=932;当前 {conversion_codepage},按 UIF 行为禁用"
            );
            use_tunnel = false;
        }
        tunnel_mapping = section
            .get("tunnel_mapping")
            .and_then(Value::as_str)
            .filter(|m| !m.is_empty())
            .map(str::to_string);

        let mut rules = 0usize;
        let mut render_rules = 0usize;
        let mut ui_rules = 0usize;
        if let Some(items) = section.get("rules").and_then(Value::as_array) {
            for rule in items {
                rules += 1;
                let Some(kind) = rule.get("type").and_then(Value::as_str) else {
                    log::warn!(target: "yu-engine::uif", "[uif] text_processor rule 缺 type,跳过");
                    continue;
                };
                let rule_mask = parse_api_mask(rule.get("apis"), &custom_sets, &mut evidence);
                let render_hit = mask_applies(&rule_mask, &enabled_apis, Sink::Render);
                let ui_hit = mask_applies(&rule_mask, &enabled_apis, Sink::Ui);
                match kind {
                    "replace_chars" => {
                        let Some(map) = char_map_lenient(
                            rule.get("source_chars").and_then(Value::as_str),
                            rule.get("target_chars").and_then(Value::as_str),
                            "text_processor.replace_chars",
                        ) else {
                            continue;
                        };
                        if render_hit {
                            render.rules.push(TextRule::ReplaceChars(map.clone()));
                            render_rules += 1;
                        }
                        if ui_hit {
                            ui.rules.push(TextRule::ReplaceChars(map));
                            ui_rules += 1;
                        }
                    }
                    "replace_full_string" | "replace_substring" => {
                        let pairs = parse_pairs(rule, kind)?;
                        if pairs.is_empty() {
                            continue;
                        }
                        let text_rule = if kind == "replace_full_string" {
                            TextRule::ReplaceFull(pairs)
                        } else {
                            TextRule::ReplaceSubstring(pairs)
                        };
                        if render_hit {
                            render.rules.push(text_rule.clone());
                            render_rules += 1;
                        }
                        if ui_hit {
                            ui.rules.push(text_rule);
                            ui_rules += 1;
                        }
                    }
                    "overwrite" => {
                        let value = rule
                            .get("value")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        let text_rule = TextRule::Overwrite(value);
                        if render_hit {
                            render.rules.push(text_rule.clone());
                            render_rules += 1;
                        }
                        if ui_hit {
                            ui.rules.push(text_rule);
                            ui_rules += 1;
                        }
                    }
                    "replace_regex" => {
                        log::warn!(
                            target: "yu-engine::uif",
                            "[uif] text_processor.replace_regex 需要正则引擎,当前未实现;规则已跳过"
                        );
                        evidence.push("uif: replace_regex unsupported".to_string());
                    }
                    other => {
                        log::warn!(
                            target: "yu-engine::uif",
                            "[uif] 未知 text_processor rule type `{other}`,已跳过"
                        );
                    }
                }
            }
        }
        evidence.push(format!(
            "uif: text_processor rules={rules} render={render_rules} ui={ui_rules}"
        ));
    }

    // 3) SJIS 隧道:新版 text_processor.tunnel_mapping 优先,旧版顶层
    //    tunnel_decoder 次之。
    let tunnel = if use_tunnel {
        tunnel_mapping
            .as_deref()
            .map(tunnel_from_mapping)
            .transpose()?
    } else {
        let section = object.get("tunnel_decoder").filter(|s| enabled(s));
        let table = section
            .and_then(|s| s.get("mapping"))
            .and_then(Value::as_str)
            .filter(|m| !m.is_empty())
            .map(tunnel_from_mapping)
            .transpose()?;
        if let Some(table) = table.as_ref() {
            evidence.push(format!("uif: tunnel_decoder {} chars", table.len()));
        }
        table
    };
    if use_tunnel {
        if let Some(table) = tunnel.as_ref() {
            evidence.push(format!("uif: text_processor tunnel {} chars", table.len()));
        }
    }

    // 4) font_manager:资源字体 + spoof_creation。
    let font = parse_font_manager(root, object.get("font_manager"), &mut evidence)?;

    // 5) window_manager.overwrite_title。
    let window_title = object
        .get("window_manager")
        .filter(|section| enabled(section))
        .and_then(|section| section.get("overwrite_title"))
        .and_then(Value::as_str)
        .filter(|title| !title.is_empty())
        .map(str::to_string);
    if let Some(title) = window_title.as_deref() {
        evidence.push(format!("uif: window_manager title={title}"));
    }

    // 6) 识别但不在数据层模拟的 feature:显式告警,不静默。
    warn_unsupported_features(object, &mut evidence);

    Ok(Some(UifProfile {
        render,
        ui,
        font,
        window_title,
        tunnel,
        conversion_codepage,
        evidence,
    }))
}

fn warn_unsupported_features(object: &BTreeMap<String, Value>, evidence: &mut Vec<String>) {
    if let Some(section) = object.get("file_monitor") {
        if enabled(section) {
            let actions = section
                .get("actions")
                .and_then(Value::as_array)
                .map_or(0, |items| items.len());
            if actions > 0 || section.get("log_all").and_then(Value::as_bool) == Some(true) {
                log::warn!(
                    target: "yu-engine::uif",
                    "[uif] file_monitor 有 {actions} 条动作;内核不模拟文件重定向,补丁可能缺资源"
                );
                evidence.push(format!("uif: file_monitor actions={actions} (unsupported)"));
            }
        }
    }
    if let Some(section) = object.get("memory_patcher") {
        if enabled(section) {
            let patches = section
                .get("patches")
                .and_then(Value::as_object)
                .map_or(0, |items| items.len());
            if patches > 0 {
                log::warn!(
                    target: "yu-engine::uif",
                    "[uif] memory_patcher 有 {patches} 条内存补丁;内核不执行进程内存改写"
                );
                evidence.push(format!(
                    "uif: memory_patcher patches={patches} (unsupported)"
                ));
            }
        }
    }
    if let Some(section) = object.get("custom_feature") {
        if enabled(section) {
            log::warn!(
                target: "yu-engine::uif",
                "[uif] custom_feature 需要加载自定义 DLL;内核不执行注入"
            );
            evidence.push("uif: custom_feature (unsupported)".to_string());
        }
    }
    if object.get("locale_emulator").is_some_and(enabled) {
        log::info!(
            target: "yu-engine::uif",
            "[uif] locale_emulator 是 Windows 宿主行为;内核自己处理编码,忽略"
        );
        evidence.push("uif: locale_emulator (host-level, ignored)".to_string());
    }
}

fn parse_font_manager(
    root: &Path,
    section: Option<&Value>,
    evidence: &mut Vec<String>,
) -> Result<Option<PatchFont>, Failure> {
    let Some(section) = section.filter(|s| enabled(s)) else {
        return Ok(None);
    };
    let spoof_creation = section.get("spoof_creation").filter(|s| enabled(s));
    let override_face = spoof_creation
        .and_then(|s| s.get("override_face"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let override_charset = spoof_creation
        .and_then(|s| s.get("override_charset"))
        .and_then(Value::as_u64);
    let spoof_enumeration = section.get("spoof_enumeration").filter(|s| enabled(s));
    if spoof_enumeration.is_some() {
        evidence.push("uif: font_manager spoof_enumeration (ignored by renderer)".to_string());
    }
    if let Some(charset) = override_charset {
        evidence.push(format!(
            "uif: font_manager override_charset={charset} (ignored)"
        ));
    }

    let files = section
        .get("resource_files")
        .map(parse_string_list)
        .transpose()?
        .unwrap_or_default();
    if files.is_empty() {
        if override_face.is_some() {
            log::warn!(
                target: "yu-engine::uif",
                "[uif] font_manager 有 override_face 但没有 resource_files;无法注入字体"
            );
        }
        return Ok(None);
    }
    let mut existing = Vec::new();
    for rel in &files {
        let path = resolve_relative(root, rel);
        if path.is_file() {
            existing.push(path);
        } else {
            log::warn!(
                target: "yu-engine::uif",
                "[uif] font_manager 资源字体不存在: {}",
                path.display()
            );
        }
    }
    if existing.is_empty() {
        return Ok(None);
    }
    if existing.len() > 1 {
        log::warn!(
            target: "yu-engine::uif",
            "[uif] font_manager 有 {} 个资源字体;内核当前只接管一个(优先 override_face 匹配)",
            existing.len()
        );
    }

    let force = spoof_creation.is_some() && override_face.is_some();
    let chosen = if force {
        match pick_font_for_face(&existing, override_face.as_deref()) {
            Some(index) => index,
            None => {
                log::warn!(
                    target: "yu-engine::uif",
                    "[uif] 资源字体 family 与 override_face `{}` 不匹配;取第一个字体",
                    override_face.as_deref().unwrap_or("")
                );
                0
            }
        }
    } else {
        0
    };
    let path = existing[chosen].clone();
    let size = std::fs::metadata(&path)
        .map_err(|e| Failure::runtime(format!("读 {} 失败: {e}", path.display())))?
        .len();
    if size == 0 {
        return Err(Failure::runtime(format!(
            "UIF 字体 {} 是空文件",
            path.display()
        )));
    }
    if size > PatchFont::MAX_BYTES {
        return Err(Failure::runtime(format!(
            "UIF 字体 {} 超过 {}MiB",
            path.display(),
            PatchFont::MAX_BYTES / (1024 * 1024)
        )));
    }
    evidence.push(format!(
        "uif: font_manager {} face={} force={}",
        path.display(),
        override_face.as_deref().unwrap_or("-"),
        force
    ));
    Ok(Some(PatchFont {
        path,
        declared_name: override_face,
        source: "uif:font_manager".to_string(),
        force,
    }))
}

/// `override_face` 有指定时,优先选 family 名匹配的资源字体。
fn pick_font_for_face(files: &[PathBuf], face: Option<&str>) -> Option<usize> {
    let face = face?.to_ascii_lowercase();
    for (index, path) in files.iter().enumerate() {
        let Ok(meta) = std::fs::metadata(path) else {
            continue;
        };
        if meta.len() == 0 || meta.len() > PatchFont::MAX_BYTES {
            continue;
        }
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        if yu_font::families_from_bytes(&bytes)
            .iter()
            .any(|family| family.to_ascii_lowercase() == face)
        {
            return Some(index);
        }
    }
    None
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ApiMask {
    All,
    Set(BTreeSet<String>),
}

impl ApiMask {
    fn matches(&self, api: &str) -> bool {
        match self {
            ApiMask::All => true,
            ApiMask::Set(set) => set.contains(api),
        }
    }
}

fn parse_api_mask(
    value: Option<&Value>,
    custom_sets: &BTreeMap<String, BTreeSet<String>>,
    evidence: &mut Vec<String>,
) -> ApiMask {
    let Some(value) = value else {
        return ApiMask::All;
    };
    if value.is_null() {
        return ApiMask::All;
    }
    let mut set = BTreeSet::new();
    let mut all = false;
    collect_mask(value, custom_sets, &mut set, &mut all, evidence);
    if all {
        ApiMask::All
    } else {
        ApiMask::Set(set)
    }
}

fn collect_mask(
    value: &Value,
    custom_sets: &BTreeMap<String, BTreeSet<String>>,
    set: &mut BTreeSet<String>,
    all: &mut bool,
    evidence: &mut Vec<String>,
) {
    match value {
        Value::Array(items) => {
            for item in items {
                collect_mask(item, custom_sets, set, all, evidence);
            }
        }
        Value::String(name) => {
            let name = name.trim();
            if name == "*" {
                *all = true;
            } else if let Some(set_name) = name.strip_prefix('@') {
                let key = set_name.to_ascii_lowercase();
                if let Some(members) = custom_sets.get(&key) {
                    set.extend(members.iter().cloned());
                } else if let Some(members) = default_api_set(&key) {
                    set.extend(members.iter().map(|m| (*m).to_string()));
                } else {
                    log::warn!(
                        target: "yu-engine::uif",
                        "[uif] 未知 api set `@{set_name}`(按 UIF 行为忽略)"
                    );
                    evidence.push(format!("uif: unknown api set @{set_name}"));
                }
            } else if !name.is_empty() {
                set.insert(name.to_ascii_lowercase());
            }
        }
        _ => {}
    }
}

fn parse_custom_api_sets(
    text_processor: &Value,
    evidence: &mut Vec<String>,
) -> BTreeMap<String, BTreeSet<String>> {
    let mut custom = BTreeMap::new();
    let Some(object) = text_processor.get("api_sets").and_then(Value::as_object) else {
        return custom;
    };
    for (name, value) in object {
        let mask = parse_api_mask(Some(value), &custom, evidence);
        let members = match mask {
            ApiMask::All => all_api_names(),
            ApiMask::Set(set) => set,
        };
        custom.insert(name.to_ascii_lowercase(), members);
    }
    if !custom.is_empty() {
        evidence.push(format!("uif: custom api_sets={}", custom.len()));
    }
    custom
}

fn default_api_set(name: &str) -> Option<&'static [&'static str]> {
    DEFAULT_API_SETS
        .iter()
        .find(|(set, _)| *set == name)
        .map(|(_, members)| *members)
}

fn all_api_names() -> BTreeSet<String> {
    RENDER_APIS
        .iter()
        .chain(UI_APIS)
        .map(|name| (*name).to_string())
        .collect()
}

#[derive(Clone, Copy)]
enum Sink {
    Render,
    Ui,
}

fn mask_applies(rule: &ApiMask, enabled: &ApiMask, sink: Sink) -> bool {
    let apis: &[&str] = match sink {
        Sink::Render => RENDER_APIS,
        Sink::Ui => UI_APIS,
    };
    apis.iter()
        .any(|api| rule.matches(api) && enabled.matches(api))
}

fn enabled(section: &Value) -> bool {
    section.get("enable").and_then(Value::as_bool) == Some(true)
}

fn resolve_relative(root: &Path, rel: &str) -> PathBuf {
    let path = PathBuf::from(rel);
    if path.is_absolute() {
        path
    } else {
        root.join(path)
    }
}

/// 按 UIF 的“取较短长度”语义构造映射。
///
/// 重复 source 字当前按后者覆盖(UIF 旧 `character_substitution` 的
/// `std::map` 同);`text_processor.replace_chars` 是首匹配,只有映射表
/// 内出现重复 source 字时才会与这里不同。
fn char_map_lenient(source: Option<&str>, target: Option<&str>, context: &str) -> Option<CharMap> {
    let (Some(source), Some(target)) = (source, target) else {
        return None;
    };
    let source: Vec<char> = source.chars().collect();
    let target: Vec<char> = target.chars().collect();
    if source.len() != target.len() {
        log::warn!(
            target: "yu-engine::uif",
            "[uif] {context}: source {} 字,target {} 字;按 UIF 行为取较短长度",
            source.len(),
            target.len()
        );
    }
    let count = source.len().min(target.len());
    if count == 0 {
        return None;
    }
    let source: String = source[..count].iter().collect();
    let target: String = target[..count].iter().collect();
    CharMap::from_pairs(&source, &target).ok()
}

fn parse_string_list(value: &Value) -> Result<Vec<String>, Failure> {
    match value {
        Value::String(text) => Ok(vec![text.clone()]),
        Value::Array(items) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| Failure::runtime("uif 规则数组里出现非字符串"))
            })
            .collect(),
        _ => Err(Failure::runtime("uif 规则字段必须是字符串或字符串数组")),
    }
}

fn parse_pairs(rule: &Value, context: &str) -> Result<Vec<(String, String)>, Failure> {
    let matches = rule
        .get("match")
        .map(parse_string_list)
        .transpose()?
        .unwrap_or_default();
    let replacements = rule
        .get("replacement")
        .map(parse_string_list)
        .transpose()?
        .unwrap_or_default();
    if matches.len() != replacements.len() {
        log::warn!(
            target: "yu-engine::uif",
            "[uif] {context}: match {} 条,replacement {} 条;按 UIF 行为取较短长度",
            matches.len(),
            replacements.len()
        );
    }
    let count = matches.len().min(replacements.len());
    Ok(matches.into_iter().zip(replacements).take(count).collect())
}

fn tunnel_from_mapping(mapping: &str) -> Result<TunnelTable, Failure> {
    let mut bytes = Vec::with_capacity(mapping.len().saturating_mul(2));
    for unit in mapping.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    TunnelTable::from_bytes(&bytes)
        .map_err(|d| Failure::runtime(format!("UIF tunnel_mapping 非法: {d}")))
}

// ── uif_config.dat(BSON)──────────────────────────────────────────────────
//
// nlohmann::json::from_bson 的常见子集:document/array/string/int32/int64/
// double/bool/null。UIF 的导出先对整份 BSON 逐字节 XOR 0xFF(config.cpp)。

fn parse_bson(raw: &[u8]) -> Result<Value, String> {
    let mut bytes = raw.to_vec();
    for byte in &mut bytes {
        *byte ^= 0xff;
    }
    let (value, used) = bson_document(&bytes, 0)?;
    if used != bytes.len() {
        return Err(format!(
            "BSON 尾部多出 {} 字节",
            bytes.len().saturating_sub(used)
        ));
    }
    Ok(value)
}

fn bson_document(bytes: &[u8], at: usize) -> Result<(Value, usize), String> {
    let length = read_i32(bytes, at, bytes.len())?;
    if length < 5 {
        return Err(format!("BSON document 长度 {length} 非法"));
    }
    let end = at + length as usize;
    if end > bytes.len() {
        return Err("BSON document 越界".to_string());
    }
    if bytes[end - 1] != 0 {
        return Err("BSON document 缺少结尾 0".to_string());
    }
    let mut object = BTreeMap::new();
    let mut pos = at + 4;
    while pos < end - 1 {
        let kind = bytes[pos];
        pos += 1;
        let (key, next) = bson_cstring(bytes, pos, end)?;
        pos = next;
        let (value, next) = bson_value(bytes, kind, pos, end)?;
        pos = next;
        object.insert(key, value);
    }
    if pos != end - 1 {
        return Err("BSON document 元素未对齐".to_string());
    }
    Ok((Value::Object(object), end))
}

fn bson_value(bytes: &[u8], kind: u8, at: usize, end: usize) -> Result<(Value, usize), String> {
    match kind {
        0x01 => {
            let value = f64::from_le_bytes(read_exact::<8>(bytes, at, end)?);
            Ok((Value::Number(value), at + 8))
        }
        0x02 | 0x0D | 0x0E => {
            let length = read_i32(bytes, at, end)?;
            if length < 1 || at + 4 + length as usize > end {
                return Err("BSON string 长度非法".to_string());
            }
            let start = at + 4;
            let stop = start + length as usize - 1;
            let text = std::str::from_utf8(&bytes[start..stop])
                .map_err(|e| format!("BSON string 不是 UTF-8: {e}"))?;
            Ok((Value::String(text.to_string()), start + length as usize))
        }
        0x03 => bson_document(bytes, at),
        0x04 => {
            let (value, next) = bson_document(bytes, at)?;
            let Value::Object(object) = value else {
                return Err("BSON array 不是 document".to_string());
            };
            let mut items = Vec::with_capacity(object.len());
            for (key, value) in object {
                let index: usize = key
                    .parse()
                    .map_err(|_| format!("BSON array 键 `{key}` 不是数字"))?;
                items.push((index, value));
            }
            items.sort_by_key(|(index, _)| *index);
            Ok((
                Value::Array(items.into_iter().map(|(_, value)| value).collect()),
                next,
            ))
        }
        0x05 => {
            let length = read_i32(bytes, at, end)?;
            if length < 0 || at + 4 + 1 + length as usize > end {
                return Err("BSON binary 长度非法".to_string());
            }
            let next = at + 4 + 1 + length as usize;
            // UIF 配置不使用 binary;保留成占位字符串,避免整份配置失败。
            Ok((Value::String(format!("<binary {length} bytes>")), next))
        }
        0x06 | 0x0A | 0x7F | 0xFF => Ok((Value::Null, at)),
        0x07 => {
            let raw = read_exact::<12>(bytes, at, end)?;
            let text = raw.iter().map(|b| format!("{b:02x}")).collect::<String>();
            Ok((Value::String(text), at + 12))
        }
        0x08 => {
            let raw = read_exact::<1>(bytes, at, end)?;
            Ok((Value::Bool(raw[0] != 0), at + 1))
        }
        0x09 | 0x11 | 0x12 => {
            let value = i64::from_le_bytes(read_exact::<8>(bytes, at, end)?);
            Ok((Value::Number(value as f64), at + 8))
        }
        0x10 => {
            let value = read_i32(bytes, at, end)?;
            Ok((Value::Number(value as f64), at + 4))
        }
        other => Err(format!("BSON 类型 0x{other:02x} 未支持")),
    }
}

fn bson_cstring(bytes: &[u8], at: usize, end: usize) -> Result<(String, usize), String> {
    let mut pos = at;
    while pos < end && bytes[pos] != 0 {
        pos += 1;
    }
    if pos >= end {
        return Err("BSON cstring 越界".to_string());
    }
    let text =
        std::str::from_utf8(&bytes[at..pos]).map_err(|e| format!("BSON key 不是 UTF-8: {e}"))?;
    Ok((text.to_string(), pos + 1))
}

fn read_exact<const N: usize>(bytes: &[u8], at: usize, end: usize) -> Result<[u8; N], String> {
    if at + N > end || at + N > bytes.len() {
        return Err("BSON 读取越界".to_string());
    }
    let mut out = [0u8; N];
    out.copy_from_slice(&bytes[at..at + N]);
    Ok(out)
}

fn read_i32(bytes: &[u8], at: usize, end: usize) -> Result<i32, String> {
    let raw = read_exact::<4>(bytes, at, end)?;
    Ok(i32::from_le_bytes(raw))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn msg_api_set_only_covers_window_text() {
        let custom = BTreeMap::new();
        let mut evidence = Vec::new();
        let mask = parse_api_mask(
            Some(&json::Value::String("@MSG".into())),
            &custom,
            &mut evidence,
        );
        assert!(mask.matches("nccreate"));
        assert!(mask.matches("settext"));
        assert!(!mask.matches("messageboxa"));
        assert!(!mask.matches("appendmenua"));
    }

    #[test]
    fn custom_api_sets_override_defaults() {
        let tp = json::parse(
            r#"{
                "api_sets": {
                    "MSG": ["TextOutA"],
                    "GlyphRendering": ["@GetGlyphOutline", "@GetTextExtentExPoint"]
                }
            }"#,
        )
        .unwrap();
        let mut evidence = Vec::new();
        let custom = parse_custom_api_sets(&tp, &mut evidence);
        let mut evidence = Vec::new();
        let mask = parse_api_mask(
            Some(&json::Value::String("@MSG".into())),
            &custom,
            &mut evidence,
        );
        assert!(mask.matches("textouta"));
        assert!(!mask.matches("nccreate"));
        let glyph = parse_api_mask(
            Some(&json::Value::String("@GlyphRendering".into())),
            &custom,
            &mut evidence,
        );
        assert!(glyph.matches("getglyphoutlinea"));
        assert!(glyph.matches("gettextextentexpointw"));
    }

    #[test]
    fn star_mask_enables_all_apis() {
        let mut evidence = Vec::new();
        let mask = parse_api_mask(
            Some(&json::Value::String("*".into())),
            &BTreeMap::new(),
            &mut evidence,
        );
        assert!(matches!(mask, ApiMask::All));
    }

    #[test]
    fn json_comments_and_bom_are_stripped() {
        let text = "\u{feff}{ // line\n \"a\": 1, /* block */ \"b\": \"//x\" }";
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        let value = json::parse(&strip_json_comments(text)).unwrap();
        assert_eq!(value.get("a").and_then(Value::as_u64), Some(1));
        assert_eq!(value.get("b").and_then(Value::as_str), Some("//x"));
    }

    #[test]
    fn bson_roundtrip_supports_uif_config_subset() {
        fn doc(body: &[u8]) -> Vec<u8> {
            let mut out = ((body.len() + 5) as i32).to_le_bytes().to_vec();
            out.extend_from_slice(body);
            out.push(0);
            out
        }
        fn element(kind: u8, key: &str, payload: &[u8]) -> Vec<u8> {
            let mut out = vec![kind];
            out.extend_from_slice(key.as_bytes());
            out.push(0);
            out.extend_from_slice(payload);
            out
        }
        fn string_payload(value: &str) -> Vec<u8> {
            let mut out = ((value.len() + 1) as i32).to_le_bytes().to_vec();
            out.extend_from_slice(value.as_bytes());
            out.push(0);
            out
        }

        let enable = element(0x08, "enable", &[1]);
        let text_processor = element(0x03, "text_processor", &doc(&enable));
        let count = element(0x10, "count", &3i32.to_le_bytes());
        let mut bytes = doc(&[text_processor, count].concat());
        for byte in &mut bytes {
            *byte ^= 0xff;
        }
        let value = parse_bson(&bytes).unwrap();
        assert_eq!(
            value
                .get("text_processor")
                .and_then(|v| v.get("enable"))
                .and_then(Value::as_bool),
            Some(true)
        );
        assert_eq!(value.get("count").and_then(Value::as_u64), Some(3));

        let array_body: Vec<u8> = [
            element(0x02, "0", &string_payload("x")),
            element(0x02, "1", &string_payload("y")),
        ]
        .concat();
        let mut bytes = doc(&element(0x04, "rules", &doc(&array_body)));
        for byte in &mut bytes {
            *byte ^= 0xff;
        }
        let value = parse_bson(&bytes).unwrap();
        assert_eq!(
            value
                .get("rules")
                .and_then(Value::as_array)
                .map(|items| items.len()),
            Some(2)
        );
    }
}
