#!/usr/bin/env python3
"""Validate a YU-RIS `translate.json` (schema yuris-translate-2; v1 accepted).

Checks structure, unique keys, counts, character-glossary consistency, speaker
prefixes, control-token preservation, line boundaries, length ratios, whether
each translation can be encoded by its game codec, and fixed-cell UI width
(full-width source labels must not gain half-width ASCII).

Stdlib only. Exit code 1 on errors, 0 on success (warnings allowed).

The runtime loader can extend the CP932 SJIS tunnel with new characters, so
`cp932` entries containing Chinese are accepted by default (`--no-cp932-tunnel`
restores strict CP932 checking for data-layer patches).

Usage:
  python validate_translate.py translate.json
  python validate_translate.py translate.json --strict
  python validate_translate.py translate.json --codec gbk --allow-unencodable
  python validate_translate.py translate.json --no-cp932-tunnel
"""

from __future__ import annotations

import argparse
import collections
import json
import re
import sys
from pathlib import Path

SCHEMAS = {"yuris-translate-1", "yuris-translate-2"}
CONTROL_RE = re.compile(r"(?:\\[A-Za-z0-9]|%[-+ 0#]*[0-9]*(?:\.[0-9]+)?[sdifxX]|\$[A-Za-z_][A-Za-z0-9_]*)")
SPEAKER_RE = re.compile(r"^【([^】]*)】")
# No hard-coded semantic defaults: marks/ruby/two-part come from
# meta.text_pipeline (written from a profile) or CLI overrides.
RUBY_OPEN = ""
RUBY_MID = ""
RUBY_CLOSE = ""
TWO_PART_SEPARATOR = ""
CLI_MARKS: list[str] = []
BRACKET_PAIRS = [
    ("【", "】"),
    ("「", "」"),
    ("『", "』"),
    ("（", "）"),
    ("(", ")"),
    ("“", "”"),
    ("‘", "’"),
    ("《", "》"),
]
CODECS = {"cp932", "gbk", "big5", "cp949", "cp1252", "utf8"}
# 固定布局/居中 UI:这些 context 的译文要尽量保持原标签的全角宽度类别。
UI_CONTEXTS = {
    "es.BT.NAME.SET",
    "es.DIALOG.YESNO.SET",
    "DIALOG",
    "MENU",
    "es._mes",
    "ES.SEL.SET",
}


class Report:
    def __init__(self, max_report: int) -> None:
        self.errors: list[str] = []
        self.warnings: list[str] = []
        self.max_report = max_report

    def error(self, message: str) -> None:
        self.errors.append(message)

    def warning(self, message: str) -> None:
        self.warnings.append(message)

    def dump(self) -> None:
        for message in self.errors[: self.max_report]:
            print(f"ERROR {message}")
        if len(self.errors) > self.max_report:
            print(f"ERROR ... {len(self.errors) - self.max_report} more errors")
        for message in self.warnings[: self.max_report]:
            print(f"WARN  {message}")
        if len(self.warnings) > self.max_report:
            print(f"WARN  ... {len(self.warnings) - self.max_report} more warnings")


def load(path: Path) -> dict:
    with path.open("r", encoding="utf-8") as handle:
        return json.load(handle)


def bracket_pair(text: str):
    for opening, closing in BRACKET_PAIRS:
        if text.startswith(opening) and text.endswith(closing) and len(text) >= len(opening) + len(closing):
            return opening, closing
    return None


def split_two_part(display: str):
    """Return (left, right) for a two-part name (e.g. `？？？／叶`), else None."""
    if not TWO_PART_SEPARATOR or TWO_PART_SEPARATOR not in display:
        return None
    left, right = display.rsplit(TWO_PART_SEPARATOR, 1)
    if left and right:
        return left, right
    return None


def build_glossary(characters: list[dict], report: Report):
    """Build prefix maps from the official `es.CHAR.NAME` semantics.

    `match` is the match string searched in dialogue prefixes; `name` is only
    what the name window shows. Only `match` participates in prefix checks.
    """
    match_variants: dict[str, dict[str, str]] = {}
    match_any: dict[str, str] = {}
    bracket_variants: dict[str, dict[str, str]] = {}
    bracket_any: dict[str, str] = {}
    name_variants: dict[str, dict[str, set[str]]] = {}
    name_any: dict[str, set[str]] = {}
    for character in characters:
        variant = character.get("variant") or ""
        match = character.get("match") or ""
        match_translation_raw = character.get("match_translation") or ""
        match_translation = match_translation_raw.strip()
        name = (character.get("name") or "").strip()
        name_translation = (character.get("name_translation") or "").strip()
        if match:
            # The loader leaves `es.CHAR.NAME` arg0 unchanged when
            # match_translation is empty, so the line prefix must stay the
            # source match string in that case. Always register the mapping.
            # Keep intentional leading/trailing spaces: the loader preserves
            # them, so stripping here would hide a real mismatch.
            target_match = match_translation_raw if match_translation else match
            match_variants.setdefault(variant, {})[match] = target_match
            match_any.setdefault(match, target_match)
            pair = bracket_pair(match)
            if pair and target_match.startswith(pair[0]) and target_match.endswith(pair[1]):
                inner_source = match[len(pair[0]) : -len(pair[1])].strip()
                inner_target = target_match[len(pair[0]) : -len(pair[1])].strip()
                if inner_source and inner_target:
                    bracket_variants.setdefault(variant, {}).setdefault(inner_source, inner_target)
                    bracket_any.setdefault(inner_source, inner_target)
        if name and name_translation:
            name_variants.setdefault(variant, {}).setdefault(name, set()).add(name_translation)
            name_any.setdefault(name, set()).add(name_translation)

    def sorted_pairs(mapping: dict[str, dict[str, str]]):
        return {
            variant: sorted(pairs.items(), key=lambda item: len(item[0]), reverse=True)
            for variant, pairs in mapping.items()
        }

    return {
        "match_variants": sorted_pairs(match_variants),
        "match_any": sorted(match_any.items(), key=lambda item: len(item[0]), reverse=True),
        "bracket_variants": bracket_variants,
        "bracket_any": bracket_any,
        "name_variants": name_variants,
        "name_any": name_any,
    }


def check_character(character: dict, report: Report) -> None:
    key = character.get("key", "<no key>")
    match = character.get("match") or ""
    name = (character.get("name") or "").strip()
    values = {}
    for field in ("match_translation", "name_translation"):
        value = character.get(field)
        if not isinstance(value, str):
            report.error(f"character {key}: missing/invalid {field}")
            values[field] = ""
        else:
            values[field] = value
    match_translation_raw = values["match_translation"]
    name_translation_raw = values["name_translation"]
    match_translation = match_translation_raw.strip()
    name_translation = name_translation_raw.strip()

    if not match and not name:
        report.error(f"character {key}: empty match and name")
    if match and not match_translation:
        report.warning(f"character {key}: empty match_translation")
    if name and not name_translation:
        report.warning(f"character {key}: empty name_translation")
    if not name and name_translation:
        report.warning(
            f"character {key}: name is empty (CG/variable name plate) but "
            "name_translation is set; it must stay empty"
        )

    if match_translation_raw:
        pair = bracket_pair(match)
        if pair and not (
            match_translation_raw.startswith(pair[0])
            and match_translation_raw.endswith(pair[1])
        ):
            report.error(
                f"character {key}: match_translation must keep {pair[0]}…{pair[1]}"
            )
        two = split_two_part(match)
        if two:
            if TWO_PART_SEPARATOR not in match_translation_raw:
                report.error(
                    f"character {key}: two-part match string {match!r} must keep "
                    f"{TWO_PART_SEPARATOR!r} in match_translation"
                )
            elif name == two[0] and name_translation_raw:
                left = match_translation_raw.rsplit(TWO_PART_SEPARATOR, 1)[0]
                if left != name_translation_raw:
                    report.warning(
                        f"character {key}: name_translation {name_translation_raw!r} "
                        f"does not match the left segment {left!r}"
                    )
    if (
        match
        and match == name
        and match_translation_raw
        and name_translation_raw
        and match_translation_raw != name_translation_raw
    ):
        report.warning(
            f"character {key}: match == name but match_translation and "
            "name_translation differ"
        )


def control_tokens(text: str) -> collections.Counter:
    return collections.Counter(CONTROL_RE.findall(text))


def check_encoding(
    text: str,
    codec: str,
    key: str,
    report: Report,
    allow: bool,
    cp932_tunnel: bool,
    tunnel_chars: set[str],
) -> None:
    if codec == "cp932" and cp932_tunnel:
        # 运行时装载器会为 CP932 表示不了的字符分配 SJIS 隧道码,并把扩展表
        # 交给渲染器;这里只统计全局唯一字符数,容量在末尾汇总检查。
        for character in text:
            if ord(character) >= 0x80:
                try:
                    character.encode("cp932")
                except UnicodeEncodeError:
                    tunnel_chars.add(character)
        return
    try:
        text.encode(codec)
    except UnicodeEncodeError as error:
        character = text[error.start] if error.start < len(text) else "?"
        message = (
            f"text {key}: U+{ord(character):04X} ({character!r}) is not encodable in {codec}"
        )
        if allow:
            report.warning(message)
        else:
            report.error(message)


def width_risk(source: str, translation: str) -> bool:
    """源标签没有半角 ASCII,译文却引入半角字母/数字/空格。"""
    def halfwidth_ascii(text: str) -> bool:
        return any(c.isascii() and (c.isalnum() or c == " ") for c in text)
    return not halfwidth_ascii(source) and halfwidth_ascii(translation)


def check_ui_width(source: str, translation: str, key: str, report: Report) -> None:
    if width_risk(source, translation):
        report.warning(
            f"{key}: UI text introduced half-width ASCII "
            "(may break fixed-cell centering; prefer full-width forms)"
        )


def ruby_spans(text: str) -> list[str]:
    if not (RUBY_OPEN and RUBY_CLOSE):
        return []
    pattern = re.compile(re.escape(RUBY_OPEN) + "(.*?)" + re.escape(RUBY_CLOSE))
    return pattern.findall(text)


def check_ruby(source: str, translation: str, key: str, report: Report) -> None:
    """The engine's es.TX.RUBY.CHK silently ignores unmatched markers."""
    source_spans = ruby_spans(source)
    target_spans = ruby_spans(translation)
    if not source_spans and not target_spans:
        return
    if len(source_spans) != len(target_spans):
        report.error(
            f"text {key}: ruby span count differs "
            f"(source={len(source_spans)}, translation={len(target_spans)})"
        )
    for index, (source_span, target) in enumerate(
        zip(source_spans, target_spans), 1
    ):
        if RUBY_MID and RUBY_MID in source_span and RUBY_MID not in target:
            report.error(
                f"text {key}: ruby span {index} lost the {RUBY_MID!r} separator"
            )
            continue
        if RUBY_MID and RUBY_MID in target:
            base, reading = target.rsplit(RUBY_MID, 1)
            if not base.strip() or not reading.strip():
                report.warning(
                    f"text {key}: ruby span {index} has an empty base or reading"
                )
    source_open = source.count(RUBY_OPEN)
    target_open = translation.count(RUBY_OPEN)
    source_close = source.count(RUBY_CLOSE)
    target_close = translation.count(RUBY_CLOSE)
    if (source_open, source_close) != (target_open, target_close):
        report.error(
            f"text {key}: ruby marker count differs "
            f"({RUBY_OPEN} {source_open}->{target_open}, "
            f"{RUBY_CLOSE} {source_close}->{target_close})"
        )


def match_speaker_prefix(source: str, variant: str, glossary: dict):
    """Longest character `match` + registered recognition mark at line start."""
    pairs = list(glossary["match_variants"].get(variant, []))
    pairs.extend(glossary["match_any"])
    marks = glossary.get("recognition_marks", set())
    seen = set()
    for source_prefix, target_prefix in pairs:
        if source_prefix in seen:
            continue
        seen.add(source_prefix)
        if not source.startswith(source_prefix):
            continue
        position = len(source_prefix)
        for mark in marks:
            if mark and source.startswith(mark, position):
                return source_prefix, target_prefix, mark
    return None


def unmatched_name_prefix(source: str, variant: str, glossary: dict):
    """A registered name-window string + mark, without its match string."""
    names = set(glossary["name_variants"].get(variant, {})) | set(glossary["name_any"])
    marks = glossary.get("recognition_marks", set())
    for name in sorted(names, key=len, reverse=True):
        if not name or not source.startswith(name):
            continue
        position = len(name)
        for mark in marks:
            if mark and source.startswith(mark, position):
                return name, mark
    return None


def check_speaker_prefix(entry: dict, glossary: dict, report: Report) -> None:
    source = entry.get("text") or ""
    translation = entry.get("translation") or ""
    variant = entry.get("variant") or ""
    key = entry.get("key", "<no key>")
    matched = match_speaker_prefix(source, variant, glossary)
    if matched is not None:
        source_prefix, target_prefix, mark = matched
        expected = target_prefix + mark
        if not translation.startswith(expected):
            report.error(
                f"text {key}: speaker prefix {source_prefix + mark!r} must "
                f"translate to {expected!r} to keep es.CHAR.NAME matching"
            )
        return

    fallback = unmatched_name_prefix(source, variant, glossary)
    if fallback is not None:
        name, mark = fallback
        report.warning(
            f"text {key}: prefix {name + mark!r} matches only a name-window "
            "string; no es.CHAR.NAME match string covers it (name plate will be empty)"
        )
        return

    speaker = SPEAKER_RE.match(source)
    if not speaker:
        return
    target_speaker = SPEAKER_RE.match(translation)
    if not target_speaker:
        report.error(f"text {key}: speaker prefix 【…】 was dropped")
        return
    source_name = speaker.group(1).strip()
    target_name_value = target_speaker.group(1).strip()
    expected = glossary["bracket_variants"].get(variant, {}).get(source_name)
    if expected is None:
        expected = glossary["bracket_any"].get(source_name)
    if expected is None:
        report.warning(
            f"text {key}: speaker {source_name!r} is not in the character glossary"
        )
    elif target_name_value != expected:
        report.error(
            f"text {key}: speaker {target_name_value!r} != glossary {expected!r}"
        )


def check_text(
    entry: dict,
    glossary: dict,
    codec_override: str | None,
    allow_unencodable: bool,
    cp932_tunnel: bool,
    tunnel_chars: set[str],
    max_ratio: float,
    report: Report,
) -> None:
    key = entry.get("key", "<no key>")
    source = entry.get("text")
    translation = entry.get("translation")
    if not isinstance(source, str):
        report.error(f"text {key}: missing/invalid text")
        return
    if not isinstance(translation, str):
        report.error(f"text {key}: missing/invalid translation")
        return

    if not translation.strip():
        # An empty text entry keeps the original line. If the character's
        # match_translation changes the prefix, the original line no longer
        # matches es.CHAR.NAME.SEARCH -> the name plate breaks. This includes
        # lines the translator chose not to translate.
        matched = match_speaker_prefix(source, entry.get("variant") or "", glossary)
        if matched is not None:
            source_prefix, target_prefix, mark = matched
            if target_prefix != source_prefix:
                source_full = source_prefix + mark
                target_full = target_prefix + mark
                report.error(
                    f"text {key}: match_translation changes {source_full!r} to "
                    f"{target_full!r}, but this line is untranslated; fill it "
                    "so the prefix matches (or leave match_translation empty)"
                )
        report.warning(f"text {key}: empty translation (original kept)")
        return

    source_tokens = control_tokens(source)
    target_tokens = control_tokens(translation)
    if source_tokens != target_tokens:
        missing = source_tokens - target_tokens
        extra = target_tokens - source_tokens
        report.error(
            f"text {key}: control tokens differ (missing={dict(missing)}, extra={dict(extra)})"
        )

    if ("\n" in translation or "\r" in translation) and not (
        "\n" in source or "\r" in source
    ):
        report.error(f"text {key}: translation adds a line break")

    # 外置剧本的行内/裸文本没有引号保护:这些序列会被 DSL 当注释/场景
    # 标记/命令前缀,运行时会拒绝替换并保留原文。
    if entry.get("source") == "scenario" and entry.get("kind") == "text":
        stripped = translation.lstrip()
        if "//" in translation or "/*" in translation:
            report.error(f"text {key}: bare scenario text contains // or /*")
        if stripped.startswith(("#", "\\")):
            report.error(f"text {key}: bare scenario text starts with # or backslash")

    check_speaker_prefix(entry, glossary, report)
    check_ruby(source, translation, key, report)

    codec = entry.get("codec") or "cp932"
    if codec_override is not None:
        codec = None if codec_override == "none" else codec_override
    if codec in CODECS:
        check_encoding(
            translation,
            codec,
            key,
            report,
            allow_unencodable,
            cp932_tunnel,
            tunnel_chars,
        )

    if source:
        ratio = len(translation) / len(source)
        if ratio > max_ratio:
            report.warning(
                f"text {key}: long translation ({ratio:.2f}x, limit {max_ratio:.2f}x)"
            )
        elif ratio < 0.25:
            report.warning(f"text {key}: suspiciously short ({ratio:.2f}x)")


def main() -> int:
    global RUBY_OPEN, RUBY_MID, RUBY_CLOSE, TWO_PART_SEPARATOR
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("path", type=Path, help="translate.json")
    parser.add_argument(
        "--codec",
        choices=["auto", "none", *sorted(CODECS)],
        default="auto",
        help="override per-entry codec; 'none' skips encoding checks",
    )
    parser.add_argument(
        "--allow-unencodable",
        action="store_true",
        help="downgrade encoding failures to warnings",
    )
    parser.add_argument(
        "--no-cp932-tunnel",
        action="store_true",
        help="require cp932 translations to be directly encodable (data-layer patch)",
    )
    parser.add_argument(
        "--strict",
        action="store_true",
        help="treat empty translations as errors",
    )
    parser.add_argument(
        "--max-ratio",
        type=float,
        default=2.0,
        help="length-ratio warning threshold (default 2.0)",
    )
    parser.add_argument(
        "--mark",
        action="append",
        default=[],
        help="recognition mark appended to a character match string "
        "(e.g. 「); repeatable. Overrides profile/meta marks",
    )
    parser.add_argument(
        "--ruby-open",
        default=None,
        help="ruby opening marker (default: meta.text_pipeline.ruby.open)",
    )
    parser.add_argument(
        "--ruby-mid",
        default=None,
        help="ruby middle separator (default: meta.text_pipeline.ruby.mid)",
    )
    parser.add_argument(
        "--ruby-close",
        default=None,
        help="ruby closing marker (default: meta.text_pipeline.ruby.close)",
    )
    parser.add_argument(
        "--two-part-separator",
        default=None,
        help="separator in two-part match strings "
        "(default: meta.text_pipeline.two_part_separator)",
    )
    parser.add_argument("--max-report", type=int, default=100)
    args = parser.parse_args()

    report = Report(args.max_report)
    try:
        document = load(args.path)
    except (OSError, json.JSONDecodeError) as error:
        print(f"ERROR cannot read {args.path}: {error}")
        return 1

    schema = document.get("schema")
    if schema not in SCHEMAS:
        report.error(f"schema must be one of {sorted(SCHEMAS)!r}, got {schema!r}")
    characters = document.get("characters")
    text = document.get("text")
    choices = document.get("choices", [])
    literals = document.get("literals", [])
    meta = document.get("meta")
    if not isinstance(characters, list):
        report.error("characters must be an array")
        characters = []
    # Normalize the legacy v1 field names into the v2 `match` vocabulary.
    if schema == "yuris-translate-1":
        for character in characters:
            character["match"] = character.get("display", "")
            character["match_translation"] = character.get("display_translation", "")
    if not isinstance(text, list):
        report.error("text must be an array")
        text = []
    if not isinstance(choices, list):
        report.error("choices must be an array when present")
        choices = []
    if not isinstance(literals, list):
        report.error("literals must be an array when present")
        literals = []
    if not isinstance(meta, dict):
        report.error("meta must be an object")
        meta = {}

    # Every name/ruby/two-part convention is game-specific. Read it from the
    # exported profile (`meta.text_pipeline`); CLI flags are explicit overrides.
    # With no profile and no overrides, semantic checks are skipped instead of
    # guessing ERIS defaults.
    pipeline = meta.get("text_pipeline")
    if not isinstance(pipeline, dict):
        pipeline = {}
    ruby = pipeline.get("ruby")
    if not isinstance(ruby, dict):
        ruby = {}
    ruby_open = args.ruby_open if args.ruby_open is not None else ruby.get("open") or ""
    ruby_mid = args.ruby_mid if args.ruby_mid is not None else ruby.get("mid") or ""
    ruby_close = args.ruby_close if args.ruby_close is not None else ruby.get("close") or ""
    two_part = (
        args.two_part_separator
        if args.two_part_separator is not None
        else pipeline.get("two_part_separator") or ""
    )
    RUBY_OPEN = ruby_open
    RUBY_MID = ruby_mid
    RUBY_CLOSE = ruby_close
    TWO_PART_SEPARATOR = two_part
    CLI_MARKS[:] = [mark for mark in args.mark if mark]

    registered_marks: set[str] = set()
    if CLI_MARKS:
        registered_marks.update(CLI_MARKS)
    else:
        raw_profile_marks = pipeline.get("marks")
        if isinstance(raw_profile_marks, list):
            registered_marks.update(
                mark for mark in raw_profile_marks if isinstance(mark, str) and mark
            )
        raw_marks = meta.get("character_marks")
        if not registered_marks and isinstance(raw_marks, list):
            registered_marks.update(
                item.get("mark")
                for item in raw_marks
                if isinstance(item, dict)
                and isinstance(item.get("mark"), str)
                and item.get("mark")
            )
    if not registered_marks:
        report.warning(
            "no text_pipeline.marks / character_marks / --mark: "
            "speaker-prefix checks are skipped"
        )

    counts = meta.get("counts") if isinstance(meta.get("counts"), dict) else {}
    if counts:
        if counts.get("characters") != len(characters):
            report.error(
                f"meta.counts.characters={counts.get('characters')} != {len(characters)}"
            )
        if counts.get("text") != len(text):
            report.error(f"meta.counts.text={counts.get('text')} != {len(text)}")
        if "choices" in counts and counts.get("choices") != len(choices):
            report.error(
                f"meta.counts.choices={counts.get('choices')} != {len(choices)}"
            )
        if "literals" in counts and counts.get("literals") != len(literals):
            report.error(
                f"meta.counts.literals={counts.get('literals')} != {len(literals)}"
            )
        word = sum(1 for entry in text if entry.get("source") == "word")
        scenario = sum(1 for entry in text if entry.get("source") == "scenario")
        if counts.get("word_units") != word:
            report.error(f"meta.counts.word_units={counts.get('word_units')} != {word}")
        if counts.get("scenario_units") != scenario:
            report.error(
                f"meta.counts.scenario_units={counts.get('scenario_units')} != {scenario}"
            )

    keys: list[str] = []
    for entry in characters + text + choices + literals:
        key = entry.get("key")
        if not isinstance(key, str) or not key:
            report.error("entry without a string key")
        else:
            keys.append(key)
    duplicates = [key for key, count in collections.Counter(keys).items() if count > 1]
    for key in duplicates:
        report.error(f"duplicate key: {key}")

    codec_override = None if args.codec == "auto" else args.codec
    tunnel_chars: set[str] = set()
    for character in characters:
        check_character(character, report)
        codec = character.get("codec") or "cp932"
        if codec_override is not None:
            codec = None if codec_override == "none" else codec_override
        if codec in CODECS:
            for field in ("match_translation", "name_translation"):
                value = character.get(field)
                if isinstance(value, str) and value.strip():
                    check_encoding(
                        value,
                        codec,
                        f"{character.get('key', '<character>')} {field}",
                        report,
                        args.allow_unencodable,
                        not args.no_cp932_tunnel,
                        tunnel_chars,
                    )
    glossary = build_glossary(characters, report)
    glossary["recognition_marks"] = registered_marks

    for entry in choices:
        key = entry.get("key", "<no key>")
        translation = entry.get("translation")
        if translation is None:
            continue
        if not isinstance(translation, str):
            report.error(f"choice {key}: invalid translation")
            continue
        if not translation.strip():
            message = f"choice {key}: empty translation (original kept)"
            if args.strict:
                report.error(message)
            else:
                report.warning(message)
            continue
        check_ui_width(entry.get("text") or "", translation, f"choice {key}", report)
        codec = entry.get("codec") or "cp932"
        if codec_override is not None:
            codec = None if codec_override == "none" else codec_override
        if codec in CODECS:
            check_encoding(
                translation,
                codec,
                key,
                report,
                args.allow_unencodable,
                not args.no_cp932_tunnel,
                tunnel_chars,
            )
    for entry in literals:
        key = entry.get("key", "<no key>")
        translation = entry.get("translation")
        if not isinstance(translation, str):
            report.error(f"literal {key}: invalid translation")
            continue
        if not translation.strip():
            # 大量 literals 是内部 ID/调试串,空译文是正常选择;不报警。
            continue
        source = entry.get("text") or ""
        source_tokens = control_tokens(source)
        target_tokens = control_tokens(translation)
        if source_tokens != target_tokens:
            report.error(
                f"literal {key}: control tokens differ "
                f"(missing={dict(source_tokens - target_tokens)}, "
                f"extra={dict(target_tokens - source_tokens)})"
            )
        if ("\n" in translation or "\r" in translation) and not (
            "\n" in source or "\r" in source
        ):
            report.error(f"literal {key}: translation adds a line break")
        if entry.get("context") in UI_CONTEXTS:
            check_ui_width(source, translation, f"literal {key}", report)
        codec = entry.get("codec") or "cp932"
        if codec_override is not None:
            codec = None if codec_override == "none" else codec_override
        if codec in CODECS:
            check_encoding(
                translation,
                codec,
                key,
                report,
                args.allow_unencodable,
                not args.no_cp932_tunnel,
                tunnel_chars,
            )

    for entry in text:
        source = entry.get("text") or ""
        if not (entry.get("translation") or "").strip() and args.strict:
            report.error(f"text {entry.get('key')}: empty translation (--strict)")
        check_text(
            entry,
            glossary,
            codec_override,
            args.allow_unencodable,
            not args.no_cp932_tunnel,
            tunnel_chars,
            args.max_ratio,
            report,
        )

    if tunnel_chars:
        if len(tunnel_chars) > 3400:
            report.warning(
                f"cp932 tunnel needs {len(tunnel_chars)} unique characters "
                "(official allocator capacity is about 3400; loader will fail)"
            )
        print(f"cp932 tunnel: {len(tunnel_chars)} unique characters")
    report.dump()
    print(
        f"summary: characters={len(characters)} choices={len(choices)} "
        f"literals={len(literals)} text={len(text)} "
        f"errors={len(report.errors)} warnings={len(report.warnings)}"
    )
    return 1 if report.errors else 0


if __name__ == "__main__":
    sys.exit(main())
